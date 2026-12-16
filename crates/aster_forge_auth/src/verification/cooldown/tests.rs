//! Unit tests of the cooldown types: subject encoding, the derived key's pinned digests, periods
//! as configuration, and the fixed error texts. The store is tested through the public API in
//! `tests/cooldown.rs`.

use aster_forge_crypto::MasterKey;
use aster_forge_db::DbError;
use aster_forge_validation::email::NormalizedEmail;
use sea_orm::{ConnectOptions, Database};

use aster_forge_db::clock::TxnClock;
use sea_orm::DatabaseTransaction;

use super::{
    Allowance, AllowanceCount, AllowanceWindow, COOLDOWN_KEY_LABEL, CooldownField, CooldownKey,
    CooldownPeriod, CooldownStoreError, CooldownSubject,
};
use super::{CooldownStore, SlotKey};
use crate::verification::{VerificationFieldProblem, VerificationPurpose, VerificationSubject};
use crate::{AccountId, AuthConnection};
use aster_forge_db::transaction::with_transaction;

/// Pins the clock of the store's lock-taking work to [`TxnClock`] (#852): each call fails to
/// compile if its function goes back to `&Clock` or `&self`, where `now_unlocked` compiles.
#[expect(dead_code, reason = "a compile-time pin; it never runs")]
fn lock_taking_work_reads_a_txn_clock<'a>(
    txn: &'a DatabaseTransaction,
    clock: &'a TxnClock,
    purpose: &'a VerificationPurpose,
    keys: &'a [SlotKey<'a>],
) -> impl Sized + 'a {
    CooldownStore::lock_slots(txn, clock, purpose, keys)
}

fn master() -> MasterKey {
    MasterKey::new("k".repeat(16) + &"0123456789abcdef".repeat(2)).expect("master key")
}

async fn account_subject(account: i64) -> VerificationSubject {
    let mut options = ConnectOptions::new("sqlite::memory:");
    options.max_connections(1);
    let db = Database::connect(options).await.expect("sqlite");
    let subject = with_transaction(&AuthConnection::new(&db), async |auth| {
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
        &aster_forge_utils::reverse_dns::ReverseDns::new("com.astercosm.drive.mfa-login"),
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
    let address = NormalizedEmail::parse("Alice@Example.COM").expect("address");
    assert_eq!(
        CooldownSubject::Pair(&account, &address).encode(),
        "account:42|address:alice@example.com"
    );
    assert_eq!(
        CooldownSubject::Pair(&flow, &address).encode(),
        format!("flow:{}|address:alice@example.com", "ab".repeat(32))
    );
    // An address may contain `|`, but only an address starts with `address:`.
    let piped = NormalizedEmail::parse("a|b@example.com").expect("address");
    assert!(
        CooldownSubject::Address(&piped)
            .encode()
            .starts_with("address:")
    );
    assert!(
        !CooldownSubject::Pair(&account, &piped)
            .encode()
            .starts_with("address:")
    );
    assert_eq!(
        CooldownSubject::Pair(&account, &address).account(),
        Some(AccountId::new(42))
    );
    assert_eq!(CooldownSubject::Pair(&flow, &address).account(), None);
    assert_eq!(CooldownSubject::Address(&address).account(), None);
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
        (
            CooldownSubject::Pair(&account, &address),
            "547c3146e10d7a94ac20cf83d02b898d237af0c9c7795115a69110d6de081f4d",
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

/// Configuration loading refuses a bad period with the period's message, and a period
/// round-trips as a plain number of seconds.
#[test]
fn periods_load_as_seconds_and_refuse_bad_values() {
    let period: CooldownPeriod = serde_json::from_str("60").expect("60 s");
    assert_eq!(period.as_secs(), 60);
    assert_eq!(serde_json::to_string(&period).expect("serialize"), "60");
    let most: CooldownPeriod = serde_json::from_str("86400").expect("a day");
    assert_eq!(most.as_secs(), 86_400);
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
            .contains("cooldown period (seconds) must be between 1 and 86400"),
        "{error}"
    );
}

fn window(count: u64, secs: u64) -> AllowanceWindow {
    AllowanceWindow::new(
        AllowanceCount::try_from(count).expect("count"),
        CooldownPeriod::try_from(secs).expect("period"),
    )
}

/// An allowance has one to four windows of distinct periods, kept ascending by period (the
/// lock order); a plain cooldown is one window of one.
#[test]
fn allowances_take_one_to_four_windows_of_distinct_periods() {
    let allowance =
        Allowance::new(&[window(4, 3600), window(1, 60), window(4, 86_400)]).expect("allowance");
    assert_eq!(
        allowance.windows(),
        [window(1, 60), window(4, 3600), window(4, 86_400)],
        "ascending by period"
    );
    assert_eq!(
        Allowance::one_per(CooldownPeriod::secs::<60>()).windows(),
        [window(1, 60)]
    );
    let refusal = |windows: &[AllowanceWindow]| match Allowance::new(windows) {
        Err(CooldownStoreError::InvalidEntry { field, problem }) => (field, problem),
        other => panic!("expected InvalidEntry, got {other:?}"),
    };
    assert_eq!(
        refusal(&[]),
        (CooldownField::Windows, VerificationFieldProblem::Empty)
    );
    assert_eq!(
        refusal(&[
            window(1, 1),
            window(1, 2),
            window(1, 3),
            window(1, 4),
            window(1, 5)
        ]),
        (
            CooldownField::Windows,
            VerificationFieldProblem::OutOfRange { min: 1, max: 4 }
        )
    );
    assert_eq!(
        refusal(&[window(1, 60), window(4, 60)]),
        (CooldownField::Windows, VerificationFieldProblem::Duplicate),
        "two windows of one period would share their slots"
    );
    assert!(Allowance::new(&[window(1, 1), window(1, 2), window(1, 3), window(1, 4)]).is_ok());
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
        CooldownStoreError::InvalidEntry {
            field: CooldownField::Windows,
            problem: VerificationFieldProblem::Duplicate,
        }
        .to_string(),
        "allowance windows must not repeat a value"
    );
    assert_eq!(
        CooldownStoreError::AccountNotHeld.to_string(),
        "the cooldown subject's account is not the one the transaction locked"
    );
    assert_eq!(
        CooldownStoreError::Clock(aster_forge_utils::time::TimestampProblem::AfterYear9999)
            .to_string(),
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
