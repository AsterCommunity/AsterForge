//! Example tables for the value types: subjects, link secrets, code inputs, targets, policies,
//! the code hash and expiry. The store is tested through the public API in
//! `tests/verification.rs`.

use aster_forge_db::DbError;
use aster_forge_db::schema::ReverseDns;
use chrono::{DateTime, Utc};
use hmac::{Hmac, KeyInit as _, Mac as _};
use sea_orm::{ConnectOptions, Database};
use sha2::{Digest as _, Sha256};

use super::error::VerificationStoreError;
use super::policy::{CodePolicy, Lifetime, MAX_LIFETIME_SECS};
use super::secret::{
    CodeHashKey, IssueId, LinkSecret, MALFORMED_CODE, code_input, fresh_code, generate_code,
    hashes_match,
};
use super::store::expiry;
use super::subject::{VerificationPurpose, VerificationSubject, VerificationTarget};
use super::{VerificationField, VerificationFieldProblem};
use crate::{AccountId, with_auth_transaction};
use aster_forge_utils::time::{LATEST_STORABLE, TimestampProblem};

fn invalid(
    result: Result<impl std::fmt::Debug, VerificationStoreError>,
) -> (VerificationField, VerificationFieldProblem) {
    match result {
        Err(VerificationStoreError::InvalidEntry { field, problem }) => (field, problem),
        other => panic!("expected InvalidEntry, got {other:?}"),
    }
}

/// The subject a transaction holding `account` gets, or its refusal.
async fn account_subject(account: i64) -> Result<VerificationSubject, VerificationStoreError> {
    let mut options = ConnectOptions::new("sqlite::memory:");
    options.max_connections(1);
    let db = Database::connect(options).await.expect("sqlite");
    let subject = with_auth_transaction(&db, async |auth| {
        let held = auth.account_locked(AccountId::new(account));
        Ok::<_, DbError>(VerificationSubject::account_of(&held))
    })
    .await
    .expect("transaction");
    db.close().await.expect("close");
    subject
}

const MFA_LOGIN: ReverseDns = ReverseDns::new("com.astercosm.drive.mfa-login");

#[tokio::test]
async fn subjects_encode_as_the_table_says() {
    assert_eq!(
        account_subject(42).await.expect("account").as_str(),
        "account:42"
    );
    assert_eq!(
        account_subject(i64::MAX).await.expect("account").as_str(),
        "account:9223372036854775807"
    );
    for refused in [0, -1, i64::MIN] {
        assert_eq!(
            invalid(account_subject(refused).await),
            (
                VerificationField::Account,
                VerificationFieldProblem::NotPositive
            ),
            "account {refused}"
        );
    }
    let flow = VerificationSubject::flow(&[0xab; 32]);
    assert_eq!(flow.as_str(), format!("flow:{}", "ab".repeat(32)));
    assert_eq!(
        VerificationSubject::product_flow(&MFA_LOGIN, 7)
            .expect("product flow")
            .as_str(),
        "com.astercosm.drive.mfa-login#7"
    );
    for refused in [0, -7] {
        assert_eq!(
            invalid(VerificationSubject::product_flow(&MFA_LOGIN, refused)),
            (
                VerificationField::ProductFlowId,
                VerificationFieldProblem::NotPositive
            )
        );
    }
}

/// The longest subject any constructor makes fits the 191-byte column: a 128-byte name and the
/// largest id are 148 bytes.
#[test]
fn the_longest_subject_fits_the_column() {
    let segment = "a".repeat(63);
    let longest = format!("{segment}.{}.c", "b".repeat(62));
    assert_eq!(longest.len(), 128);
    let name = ReverseDns::parse(&longest).expect("a 128-byte name");
    let subject = VerificationSubject::product_flow(&name, i64::MAX).expect("fits");
    assert_eq!(subject.as_str().len(), 148);
    assert!(subject.as_str().len() <= super::MAX_SUBJECT_BYTES);
}

#[tokio::test]
async fn account_subjects_read_back_their_account() {
    let account = account_subject(42).await.expect("account");
    assert_eq!(account.account(), Some(AccountId::new(42)));
    assert_eq!(VerificationSubject::flow(&[1; 32]).account(), None);
    assert_eq!(
        VerificationSubject::product_flow(&MFA_LOGIN, 42)
            .expect("product flow")
            .account(),
        None
    );
}

#[test]
fn link_secrets_parse_exactly_43_canonical_base64url_characters() {
    let generated = LinkSecret::generate();
    assert_eq!(generated.expose().len(), super::LINK_SECRET_CHARS);
    let parsed = LinkSecret::parse(generated.expose()).expect("a generated secret parses");
    assert_eq!(parsed.hash(), generated.hash());
    let valid = "A".repeat(43);
    assert!(LinkSecret::parse(&valid).is_some());
    assert!(LinkSecret::parse(&format!("{}-_", "A".repeat(40) + "Q")).is_none());
    for (input, why) in [
        ("A".repeat(42), "42 characters"),
        ("A".repeat(44), "44 characters"),
        (format!("{}=", "A".repeat(42)), "padding"),
        (format!("{} ", "A".repeat(42)), "trailing whitespace"),
        (format!(" {}", "A".repeat(42)), "leading whitespace"),
        (format!("{}+", "A".repeat(42)), "standard base64 '+'"),
        (format!("{}/", "A".repeat(42)), "standard base64 '/'"),
        // The last character carries two unused bits; `B` sets one: not canonical.
        (
            format!("{}B", "A".repeat(42)),
            "non-canonical trailing bits",
        ),
        (format!("{}é", "A".repeat(41)), "non-ASCII"),
    ] {
        assert!(LinkSecret::parse(&input).is_none(), "{why}: {input:?}");
    }
    assert_eq!(format!("{generated:?}"), "LinkSecret(..)");
}

/// A link's stored hash is the SHA-256 of its 32 bytes, so the secret's text is not stored.
#[test]
fn link_hashes_are_sha256_of_the_secret_bytes() {
    let secret = LinkSecret::parse(&"A".repeat(43)).expect("secret");
    assert_eq!(
        secret.hash(),
        aster_forge_crypto::bytes_to_hex(&Sha256::digest([0_u8; 32]))
    );
    assert!(!secret.hash().contains(secret.expose()));
}

#[test]
fn code_inputs_are_6_to_10_ascii_digits() {
    for accepted in ["123456", "1234567890", "000000"] {
        assert_eq!(
            code_input(accepted),
            Some(accepted.as_bytes()),
            "{accepted}"
        );
    }
    for refused in [
        "12345",
        "12345678901",
        "",
        "12345a",
        "123 456",
        " 123456",
        "１２３４５６",
        "١٢٣٤٥٦",
        "-12345",
    ] {
        assert_eq!(code_input(refused), None, "{refused:?}");
    }
    assert!(code_input(std::str::from_utf8(MALFORMED_CODE).expect("ascii")).is_none());
}

#[test]
fn generated_codes_have_the_policy_digits() {
    let ttl = Lifetime::from_secs(600).expect("ttl");
    for digits in [6, 8, 10] {
        let policy = CodePolicy::new(digits, 5, ttl).expect("policy");
        for _ in 0..50 {
            let code = generate_code(policy);
            assert_eq!(code.len(), usize::from(digits));
            assert!(code_input(&code).is_some(), "{}", code.as_str());
        }
    }
}

#[test]
fn targets_and_bindings_are_1_to_320_bytes_without_nul() {
    for length in [1, 319, 320] {
        let text = "a".repeat(length);
        let target = VerificationTarget::new(text.clone())
            .and_then(|target| target.with_binding(text.clone()))
            .expect("in range");
        assert_eq!(target.value(), text);
        assert_eq!(target.binding(), Some(text.as_str()));
    }
    let too_long = VerificationFieldProblem::TooLong { max_bytes: 320 };
    assert_eq!(
        invalid(VerificationTarget::new("a".repeat(321))),
        (VerificationField::Target, too_long)
    );
    assert_eq!(
        invalid(VerificationTarget::new("")),
        (VerificationField::Target, VerificationFieldProblem::Empty)
    );
    assert_eq!(
        invalid(VerificationTarget::new("a\0b")),
        (
            VerificationField::Target,
            VerificationFieldProblem::ContainsNul
        )
    );
    let target = VerificationTarget::new("new@example.com").expect("target");
    assert_eq!(
        invalid(target.clone().with_binding("a".repeat(321))),
        (VerificationField::Binding, too_long)
    );
    assert_eq!(
        invalid(target.clone().with_binding("\0")),
        (
            VerificationField::Binding,
            VerificationFieldProblem::ContainsNul
        )
    );
    // Four-byte characters count in bytes: 80 of them are 320 bytes, 81 are 324.
    assert!(VerificationTarget::new("😀".repeat(80)).is_ok());
    assert!(VerificationTarget::new("😀".repeat(81)).is_err());
    let debug = format!(
        "{:?}",
        target.with_binding("old@example.com").expect("binding")
    );
    assert!(!debug.contains("example"), "{debug}");
    assert!(debug.contains("value_bytes: 15"), "{debug}");
}

#[test]
fn lifetimes_and_code_policies_have_fixed_bounds() {
    let lifetime_range = (
        VerificationField::Lifetime,
        VerificationFieldProblem::OutOfRange {
            min: 1,
            max: u64::from(MAX_LIFETIME_SECS),
        },
    );
    assert_eq!(invalid(Lifetime::from_secs(0)), lifetime_range);
    assert_eq!(
        invalid(Lifetime::from_secs(MAX_LIFETIME_SECS + 1)),
        lifetime_range
    );
    assert_eq!(Lifetime::from_secs(1).expect("1").as_secs(), 1);
    let ttl = Lifetime::from_secs(MAX_LIFETIME_SECS).expect("max");
    for digits in [5, 11] {
        assert_eq!(
            invalid(CodePolicy::new(digits, 5, ttl)),
            (
                VerificationField::CodeDigits,
                VerificationFieldProblem::OutOfRange { min: 6, max: 10 }
            )
        );
    }
    for attempts in [0, 21] {
        assert_eq!(
            invalid(CodePolicy::new(6, attempts, ttl)),
            (
                VerificationField::CodeAttempts,
                VerificationFieldProblem::OutOfRange { min: 1, max: 20 }
            )
        );
    }
    for (digits, attempts) in [(6, 1), (10, 20)] {
        let policy = CodePolicy::new(digits, attempts, ttl).expect("in range");
        assert_eq!(
            (policy.digits(), policy.max_attempts(), policy.ttl()),
            (digits, attempts, ttl)
        );
    }
}

/// HMAC under the zero-padded key equals HMAC under the key itself, for every allowed length,
/// and the message binds purpose and subject.
#[test]
fn code_hashes_are_hmac_over_purpose_subject_and_code() {
    let purpose = VerificationPurpose::new(ReverseDns::new("com.astercosm.drive.email-code"));
    let subject = VerificationSubject::flow(&[7; 32]);
    for length in [32, 48, 64] {
        let secret = vec![0x5a; length];
        let key = CodeHashKey::new(&secret).expect("key");
        let mut expected = Hmac::<Sha256>::new_from_slice(&secret).expect("hmac");
        expected.update(
            format!(
                "code\ncom.astercosm.drive.email-code\n{}\n123456",
                subject.as_str()
            )
            .as_bytes(),
        );
        let expected = aster_forge_crypto::bytes_to_hex(&expected.finalize().into_bytes());
        assert_eq!(key.hash(&purpose, &subject, b"123456"), expected);
        assert_ne!(
            key.hash(&purpose, &subject, b"123456"),
            aster_forge_crypto::bytes_to_hex(&Sha256::digest(b"123456"))
        );
    }
    let key = CodeHashKey::new(&[1; 32]).expect("key");
    let other_purpose = VerificationPurpose::new(ReverseDns::new("com.astercosm.drive.other"));
    let other_subject = VerificationSubject::flow(&[8; 32]);
    let hash = key.hash(&purpose, &subject, b"123456");
    assert_ne!(hash, key.hash(&other_purpose, &subject, b"123456"));
    assert_ne!(hash, key.hash(&purpose, &other_subject, b"123456"));
    assert_ne!(
        hash,
        CodeHashKey::new(&[2; 32])
            .expect("key")
            .hash(&purpose, &subject, b"123456")
    );
    for length in [0, 31, 65] {
        assert_eq!(
            invalid(CodeHashKey::new(&vec![1; length])),
            (
                VerificationField::CodeHashKey,
                VerificationFieldProblem::OutOfRange { min: 32, max: 64 }
            )
        );
    }
    assert_eq!(format!("{key:?}"), "CodeHashKey(..)");
}

/// The derived key is pinned: changing the label or the derivation would orphan every code.
#[test]
fn the_derived_code_key_is_pinned() {
    let master = aster_forge_crypto::MasterKey::new("k".repeat(16) + &"0123456789abcdef".repeat(2))
        .expect("master key");
    let purpose = VerificationPurpose::new(ReverseDns::new("com.astercosm.drive.email-code"));
    let subject = VerificationSubject::flow(&[7; 32]);
    let derived = CodeHashKey::derive(&master);
    let subkey = master.derive_subkey(super::CODE_HASH_KEY_LABEL);
    assert_eq!(
        derived.hash(&purpose, &subject, b"123456"),
        CodeHashKey::new(&subkey[..])
            .expect("subkey")
            .hash(&purpose, &subject, b"123456")
    );
    assert_eq!(
        super::CODE_HASH_KEY_LABEL,
        "aster-forge/verification-code-hash/v1"
    );
    assert_eq!(
        derived.hash(&purpose, &subject, b"123456"),
        "aba2ccb61b3763c3266ad9e670f788f2803e63f2c751b14e5953a90d50f8a350",
        "HKDF-SHA256(master, label) then HMAC, cross-checked outside Rust"
    );
}

/// A new code equal to the superseded one is drawn again; another code is kept at once.
#[test]
fn a_code_equal_to_the_superseded_one_is_drawn_again() {
    let key = CodeHashKey::new(&[3; 32]).expect("key");
    let purpose = VerificationPurpose::new(ReverseDns::new("com.astercosm.drive.email-code"));
    let subject = VerificationSubject::flow(&[4; 32]);
    let hash = |code: &[u8]| key.hash(&purpose, &subject, code);
    let previous = hash(b"111111");
    let draws = std::cell::RefCell::new(vec!["333333", "222222", "111111", "111111"]);
    let generate = || zeroize::Zeroizing::new(draws.borrow_mut().pop().expect("a draw").to_owned());
    let (hashed, code) = fresh_code(Some(&previous), hash, generate);
    assert_eq!(
        code.as_str(),
        "222222",
        "both draws equal to the superseded code were dropped"
    );
    assert_eq!(hashed, hash(b"222222"));
    assert_eq!(draws.borrow().len(), 1);
    let (_, first) = fresh_code(None, hash, || zeroize::Zeroizing::new("111111".to_owned()));
    assert_eq!(
        first.as_str(),
        "111111",
        "nothing to avoid without a superseded code"
    );
}

#[test]
fn issue_ids_are_32_lowercase_hex_and_distinct() {
    let first = IssueId::generate();
    let second = IssueId::generate();
    assert_ne!(first, second);
    for id in [&first, &second] {
        assert_eq!(id.as_str().len(), 32);
        assert!(
            id.as_str()
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        );
        assert_eq!(id.to_string(), id.as_str());
    }
}

#[test]
fn hashes_match_only_when_equal() {
    let hash = "ab".repeat(32);
    assert!(hashes_match(&hash, &hash.clone()));
    assert!(!hashes_match(&hash, &"ab".repeat(31)));
    let mut last = hash.clone();
    last.replace_range(63.., "c");
    assert!(!hashes_match(&hash, &last));
}

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 0).expect("time")
}

#[test]
fn expiry_is_the_earlier_of_ttl_and_not_after() {
    let now = at(1_800_000_000);
    let ttl = Lifetime::from_secs(600).expect("ttl");
    assert_eq!(expiry(now, ttl).expect("ttl"), at(1_800_000_600));
    assert_eq!(
        expiry(now, ttl.not_after(at(1_800_000_300))).expect("cap"),
        at(1_800_000_300)
    );
    assert_eq!(
        expiry(now, ttl.not_after(at(1_800_000_900))).expect("ttl"),
        at(1_800_000_600)
    );
    // The cap keeps microseconds (#219); finer digits are truncated like every stored time.
    let fractional = at(1_800_000_300) + chrono::TimeDelta::nanoseconds(999_999_999);
    assert_eq!(
        expiry(now, ttl.not_after(fractional)).expect("cap"),
        at(1_800_000_300) + chrono::TimeDelta::microseconds(999_999)
    );
    // One microsecond after `now` is in the future; the same instant is not.
    assert_eq!(
        expiry(now, ttl.not_after(now + chrono::TimeDelta::microseconds(1))).expect("1 µs"),
        now + chrono::TimeDelta::microseconds(1)
    );
    // A cap inside a leap second is not a time the store can place.
    let leap = chrono::NaiveDate::from_ymd_opt(2026, 12, 31)
        .and_then(|date| date.and_hms_nano_opt(23, 59, 59, 1_500_000_000))
        .expect("leap second")
        .and_utc();
    assert_eq!(
        invalid(expiry(at(1_798_761_000), ttl.not_after(leap))),
        (
            VerificationField::NotAfter,
            VerificationFieldProblem::Timestamp(TimestampProblem::LeapSecond)
        )
    );
    assert_eq!(
        expiry(now, ttl.not_after(at(1_800_000_001))).expect("one second"),
        at(1_800_000_001)
    );
    for cap in [
        now,
        at(1_799_999_999),
        now + chrono::TimeDelta::nanoseconds(999),
        DateTime::<Utc>::MIN_UTC,
    ] {
        assert_eq!(
            invalid(expiry(now, ttl.not_after(cap))),
            (
                VerificationField::NotAfter,
                VerificationFieldProblem::NotInTheFuture
            )
        );
    }
    let last = LATEST_STORABLE;
    assert!(matches!(
        expiry(
            last - chrono::TimeDelta::seconds(600) + chrono::TimeDelta::microseconds(1),
            ttl
        ),
        Err(VerificationStoreError::Clock)
    ));
    assert_eq!(
        expiry(last - chrono::TimeDelta::seconds(600), ttl).expect("the last microsecond"),
        last
    );
    // The cap applies before the bound: a capped expiry every backend stores is accepted even
    // when `now + ttl` is past `LATEST_STORABLE`.
    assert_eq!(
        expiry(last - chrono::TimeDelta::seconds(10), ttl.not_after(last)).expect("capped"),
        last
    );
}

#[test]
fn errors_display_fixed_texts() {
    let database = VerificationStoreError::from(DbError::from(sea_orm::DbErr::Custom(
        "driver says secret".into(),
    )));
    assert_eq!(
        database.to_string(),
        "the verification token database operation failed"
    );
    let source = std::error::Error::source(&database).expect("source");
    assert!(source.downcast_ref::<DbError>().is_some());
    // The driver text stays inside the `DriverError`: not in `Debug`, nor in any source (#261).
    let shown = rendered(&database);
    assert!(!shown.contains("secret"), "{shown}");
    assert_eq!(
        VerificationStoreError::InvalidEntry {
            field: VerificationField::Target,
            problem: VerificationFieldProblem::TooLong { max_bytes: 320 },
        }
        .to_string(),
        "verification target must be at most 320 bytes"
    );
    assert_eq!(
        VerificationStoreError::AccountNotHeld.to_string(),
        "the verification subject's account is not the one the transaction locked"
    );
}

/// Everything the error prints: its `Debug` and the `Display` of every error in its chain.
fn rendered(error: &(dyn std::error::Error + 'static)) -> String {
    let mut shown = format!("{error:?}");
    let mut next = Some(error);
    while let Some(error) = next {
        shown.push('\n');
        shown.push_str(&error.to_string());
        next = error.source();
    }
    shown
}
