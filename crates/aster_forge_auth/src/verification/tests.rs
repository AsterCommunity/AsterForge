//! Example tables for the value types: subjects, link secrets, code inputs, targets, policies,
//! the code hash and expiry. The store is tested through the public API in
//! `tests/verification.rs`.

use aster_forge_db::DbError;
use aster_forge_db::schema::ReverseDns;
use chrono::{DateTime, Utc};
use sea_orm::{ConnectOptions, Database};

use super::error::VerificationStoreError;
use super::policy::{CodePolicy, Lifetime};
use super::secret::{
    CodeHashKey, IssueId, LinkKey, LinkSecret, MALFORMED_CODE, code_input, fresh_code,
    generate_code,
};
use super::store::expiry;
use super::subject::{VerificationPurpose, VerificationSubject, VerificationTarget};
use super::{CodeAttempts, CodeDigits, TokenTtl, VerificationField, VerificationFieldProblem};
use crate::shared::{AccountId, AuthConnection};
use aster_forge_db::transaction::with_transaction;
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
    let subject = with_transaction(&AuthConnection::new(&db), async |auth| {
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
    let generated = LinkSecret::derive(
        &LinkKey::new(&[1; 32]).expect("key"),
        &VerificationPurpose::new(ReverseDns::new("com.astercosm.drive.password-reset")),
        &VerificationSubject::flow(&[7; 32]),
        &IssueId::generate(),
    );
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

/// A link's stored hash is the SHA-256 of its 32 bytes, so the secret's text is not stored. The
/// stored form is pinned: `sha256(32 zero bytes)`, computed outside Rust.
#[test]
fn link_hashes_are_sha256_of_the_secret_bytes() {
    let secret = LinkSecret::parse(&"A".repeat(43)).expect("secret");
    assert_eq!(
        secret.hash(),
        "66687aadf862bd776c8fc18b8e9f8e20089714856ee233b3902a591d0d5f2925"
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
    let ttl = Lifetime::new(TokenTtl::secs::<600>());
    for (digits, length) in [
        (CodeDigits::new::<6>(), 6),
        (CodeDigits::new::<8>(), 8),
        (CodeDigits::new::<10>(), 10),
    ] {
        let policy = CodePolicy::new(digits, CodeAttempts::new::<5>(), ttl);
        for _ in 0..50 {
            let code = generate_code(policy);
            assert_eq!(code.len(), length);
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

/// HMAC under the zero-padded key equals HMAC under the key itself, for every allowed length,
/// and the message binds purpose and subject. The values are HMAC-SHA-256 under the unpadded key
/// over `code\ncom.astercosm.drive.email-code\n<subject>\n123456`, computed outside Rust.
#[test]
fn code_hashes_are_hmac_over_purpose_subject_and_code() {
    let purpose = VerificationPurpose::new(ReverseDns::new("com.astercosm.drive.email-code"));
    let subject = VerificationSubject::flow(&[7; 32]);
    for (length, expected) in [
        (
            32,
            "a45416407b9b1f2be7a87797fa29bde337eddff0fd8c74e24482a43c2d2beb8b",
        ),
        (
            48,
            "3d42aa07a9d5c3cd1c7b85a4981a140a4f42a8919d8187d9033ebd3500019eca",
        ),
        (
            64,
            "2d37cf47317fea559d049553f5df70edeae5f9f3d3ec9e72ca040420c81ff664",
        ),
    ] {
        let key = CodeHashKey::new(&vec![0x5a; length]).expect("key");
        assert_eq!(
            key.hash(&purpose, &subject, b"123456"),
            expected,
            "{length}"
        );
        assert_ne!(
            key.hash(&purpose, &subject, b"123456"),
            // The unkeyed SHA-256 of the code.
            "8d969eef6ecad3c29a3a629280e686cf0c3f5d5a86aff3ca12020c923adc6c92"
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

/// The derived link is pinned: changing the label, the message or the encoding would stop every
/// live link from being mailed again (they would still verify by their stored hash).
#[test]
fn the_derived_link_is_pinned() {
    let master = aster_forge_crypto::MasterKey::new("k".repeat(16) + &"0123456789abcdef".repeat(2))
        .expect("master key");
    let purpose = VerificationPurpose::new(ReverseDns::new("com.astercosm.drive.password-reset"));
    let subject = VerificationSubject::flow(&[7; 32]);
    let issue = IssueId::stored("00112233445566778899aabbccddeeff".to_owned());
    let link = LinkSecret::derive(&LinkKey::derive(&master), &purpose, &subject, &issue);
    assert_eq!(super::LINK_KEY_LABEL, "aster-forge/verification-link/v1");
    assert_eq!(
        link.expose(),
        "yyHreSgTt1R9osUu8gsSVyiRMrs4Jb3N5eJOduCcuxw",
        "HKDF-SHA256(master, label), then HMAC over link, purpose, subject and issue id, \
         cross-checked outside Rust"
    );
    assert_eq!(
        link.hash(),
        "28d792f1309eb44db9cedd5fa5bab1bb681ece5a822a70a60564c0471751b153",
        "the stored form is the SHA-256 of the 32 tag bytes"
    );
    let subkey = master.derive_subkey(super::LINK_KEY_LABEL);
    let given = LinkKey::new(&subkey[..]).expect("subkey");
    assert_eq!(
        LinkSecret::derive(&given, &purpose, &subject, &issue).hash(),
        link.hash(),
        "LinkKey::derive is LinkKey::new over the HKDF subkey"
    );
}

/// Every input moves the link: another key, purpose, subject or issue gives another secret, and
/// the same inputs give the same one (which is how a live link is mailed again).
#[test]
fn every_input_moves_the_link() {
    let key = LinkKey::new(&[1; 32]).expect("key");
    let purpose = VerificationPurpose::new(ReverseDns::new("com.astercosm.drive.password-reset"));
    let subject = VerificationSubject::flow(&[7; 32]);
    let issue = IssueId::stored("00112233445566778899aabbccddeeff".to_owned());
    let link = LinkSecret::derive(&key, &purpose, &subject, &issue).hash();
    assert_eq!(
        LinkSecret::derive(&key, &purpose, &subject, &issue).hash(),
        link,
        "the same inputs"
    );
    let other_key = LinkKey::new(&[2; 32]).expect("key");
    let other_purpose = VerificationPurpose::new(ReverseDns::new("com.astercosm.drive.activation"));
    let other_subject = VerificationSubject::flow(&[8; 32]);
    let other_issue = IssueId::stored("00112233445566778899aabbccddeef0".to_owned());
    for (other, why) in [
        (
            LinkSecret::derive(&other_key, &purpose, &subject, &issue),
            "key",
        ),
        (
            LinkSecret::derive(&key, &other_purpose, &subject, &issue),
            "purpose",
        ),
        (
            LinkSecret::derive(&key, &purpose, &other_subject, &issue),
            "subject",
        ),
        (
            LinkSecret::derive(&key, &purpose, &subject, &other_issue),
            "issue",
        ),
    ] {
        assert_ne!(other.hash(), link, "{why}");
    }
    for length in [0, 31, 65] {
        assert_eq!(
            invalid(LinkKey::new(&vec![1; length])),
            (
                VerificationField::LinkKey,
                VerificationFieldProblem::OutOfRange { min: 32, max: 64 }
            )
        );
    }
    assert_eq!(format!("{key:?}"), "LinkKey(..)");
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

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 0).expect("time")
}

#[test]
fn expiry_is_the_earlier_of_ttl_and_not_after() {
    let now = at(1_800_000_000);
    let ttl = Lifetime::new(TokenTtl::secs::<600>());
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
