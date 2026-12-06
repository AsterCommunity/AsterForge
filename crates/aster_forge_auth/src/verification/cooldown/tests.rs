//! Unit tests of the cooldown types: subject encoding, the derived key's pinned digests, period
//! bounds and serde, and the fixed error texts. The store is tested through the public API in
//! `tests/cooldown.rs`.

use aster_forge_crypto::MasterKey;
use aster_forge_db::DbError;
use aster_forge_validation::email::NormalizedEmail;
use sea_orm::{ConnectOptions, Database};

use super::{
    COOLDOWN_KEY_LABEL, CooldownField, CooldownKey, CooldownPeriod, CooldownStoreError,
    CooldownSubject, MAX_COOLDOWN_SECS,
};
use crate::verification::{VerificationFieldProblem, VerificationSubject};
use crate::{AccountId, with_auth_transaction};

fn master() -> MasterKey {
    MasterKey::new("k".repeat(16) + &"0123456789abcdef".repeat(2)).expect("master key")
}

async fn account_subject(account: i64) -> VerificationSubject {
    let mut options = ConnectOptions::new("sqlite::memory:");
    options.max_connections(1);
    let db = Database::connect(options).await.expect("sqlite");
    let subject = with_auth_transaction(&db, async |auth| {
        Ok::<_, DbError>(VerificationSubject::account_of(
            &auth.account_locked(AccountId::new(account)),
        ))
    })
    .await
    .expect("transaction")
    .expect("account subject");
    db.close().await.expect("close");
    subject
}

/// The encoding table of `CooldownSubject`'s documentation, row by row: token subjects as they
/// are, addresses in their canonical form behind `address:`.
#[tokio::test]
async fn subjects_encode_as_the_table_says() {
    let account = account_subject(42).await;
    assert_eq!(CooldownSubject::Subject(&account).encode(), "account:42");
    let flow = VerificationSubject::flow(&[0xab; 32]);
    assert_eq!(
        CooldownSubject::Subject(&flow).encode(),
        format!("flow:{}", "ab".repeat(32))
    );
    let product_flow = VerificationSubject::product_flow(
        &aster_forge_db::schema::ReverseDns::new("com.astercosm.drive.mfa-login"),
        7,
    )
    .expect("product flow");
    assert_eq!(
        CooldownSubject::Subject(&product_flow).encode(),
        "com.astercosm.drive.mfa-login#7"
    );
    for (input, encoded) in [
        ("Alice@Example.COM", "address:alice@example.com"),
        ("  bob+tag@example.com ", "address:bob+tag@example.com"),
        ("carol@BÜCHER.example", "address:carol@bücher.example"),
        (
            "carol@xn--bcher-kva.example",
            "address:carol@bücher.example",
        ),
    ] {
        let address = NormalizedEmail::parse(input).expect("address");
        assert_eq!(
            CooldownSubject::Address(&address).encode(),
            encoded,
            "{input}"
        );
    }
}

/// The derived key is pinned: changing the label, the derivation or the encoding would end
/// every running cooldown at upgrade.
#[tokio::test]
async fn the_derived_digests_are_pinned() {
    assert_eq!(COOLDOWN_KEY_LABEL, "aster-forge/verification-cooldown/v1");
    let key = CooldownKey::derive(&master());
    let address = NormalizedEmail::parse("Alice@Example.COM").expect("address");
    let account = account_subject(42).await;
    let flow = VerificationSubject::flow(&[7; 32]);
    // HKDF-SHA256(master, label) then HMAC-SHA256 over the encoded subject, cross-checked
    // outside Rust.
    for (subject, digest) in [
        (
            CooldownSubject::Address(&address),
            "a5bd96805fdb0209157ec59fe99b1d53ebcf70dbb18acb5d3775a9047d2b409f",
        ),
        (
            CooldownSubject::Subject(&account),
            "e4dda5f6b9a75feedfd875900a99dd38fe4b87bb386e13e73d082b2572dbbf22",
        ),
        (
            CooldownSubject::Subject(&flow),
            "99298c4e16cf47e60ccfe97d5ebafb3f8c5a8f38e4d3e683128854696a2d6c79",
        ),
    ] {
        assert_eq!(key.digest(&subject.encode()), digest, "{subject:?}");
    }
    let other = CooldownKey::derive(
        &MasterKey::new("z".repeat(16) + &"0123456789abcdef".repeat(2)).expect("master key"),
    );
    assert_ne!(
        other.digest("address:alice@example.com"),
        key.digest("address:alice@example.com"),
        "another master key, other digests"
    );
    assert_eq!(format!("{key:?}"), "CooldownKey(..)");
}

#[test]
fn periods_are_1_to_a_day() {
    for secs in [1, 60, MAX_COOLDOWN_SECS - 1, MAX_COOLDOWN_SECS] {
        assert_eq!(
            CooldownPeriod::from_secs(secs).expect("period").as_secs(),
            secs
        );
    }
    for secs in [0, MAX_COOLDOWN_SECS + 1, u32::MAX] {
        match CooldownPeriod::from_secs(secs) {
            Err(CooldownStoreError::InvalidEntry { field, problem }) => {
                assert_eq!(field, CooldownField::Period);
                assert_eq!(
                    problem,
                    VerificationFieldProblem::OutOfRange {
                        min: 1,
                        max: u64::from(MAX_COOLDOWN_SECS)
                    }
                );
            }
            other => panic!("{secs}: expected InvalidEntry, got {other:?}"),
        }
    }
}

/// Configuration loading refuses a bad period with the period's message, and a period
/// round-trips as a plain number of seconds.
#[test]
fn periods_load_as_seconds_and_refuse_bad_values() {
    let period: CooldownPeriod = serde_json::from_str("60").expect("60 s");
    assert_eq!(period.as_secs(), 60);
    assert_eq!(serde_json::to_string(&period).expect("serialize"), "60");
    let most: CooldownPeriod = serde_json::from_str("86400").expect("a day");
    assert_eq!(most.as_secs(), MAX_COOLDOWN_SECS);
    for refused in ["0", "86401", "-1", "1.5", "\"60\"", "null"] {
        assert!(
            serde_json::from_str::<CooldownPeriod>(refused).is_err(),
            "{refused}"
        );
    }
    let error = serde_json::from_str::<CooldownPeriod>("0").expect_err("zero");
    assert!(
        error
            .to_string()
            .contains("cooldown period must be between 1 and 86400"),
        "{error}"
    );
}

#[test]
fn errors_display_fixed_texts() {
    let database = CooldownStoreError::from(DbError::from(sea_orm::DbErr::Custom(
        "driver says alice@example.com".into(),
    )));
    assert_eq!(
        database.to_string(),
        "the cooldown database operation failed"
    );
    let source = std::error::Error::source(&database).expect("source");
    assert!(source.downcast_ref::<DbError>().is_some());
    // The driver text stays inside the `DriverError`: not in `Debug`, nor in any source (#261).
    let shown = rendered(&database);
    assert!(!shown.contains("alice"), "{shown}");
    assert_eq!(
        CooldownStoreError::InvalidEntry {
            field: CooldownField::Subjects,
            problem: VerificationFieldProblem::Empty,
        }
        .to_string(),
        "cooldown subjects must not be empty"
    );
    assert_eq!(
        CooldownStoreError::AccountNotHeld.to_string(),
        "the cooldown subject's account is not the one the transaction locked"
    );
    assert_eq!(
        CooldownStoreError::Clock.to_string(),
        "the clock is outside the range cooldowns can use"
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
