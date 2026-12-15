//! A runner's future holds the callback's result in one slot while the transaction commits
//! (#836), so a result that grows by `N` bytes grows the future by `N`, not by a multiple of it:
//! the bound is exactly one result. The attempt's await of its effects, the other one that holds
//! the result, is another suspension point and shares that space.

use super::super::{
    Attempt, TransactionEffects, TransactionOutcome, with_transaction, with_transaction_effects,
    with_transaction_effects_retrying, with_transaction_retrying,
};
use super::sqlite_db;
use crate::DbError;
use crate::retry::RetryConfig;
use sea_orm::DatabaseConnection;

/// Both results are larger than `DbError`, so their `Result`s differ by exactly the payloads'
/// difference, and several times larger than the runners' largest await that holds no result
/// (the deadline's cancel, about 3 KiB with every backend): a second copy of a smaller result
/// could hide in that await's space.
const SMALL: usize = 16 * 1024;
const LARGE: usize = 32 * 1024;

/// The runners, in the order [`sizes`] measures them.
const RUNNERS: [&str; 4] = [
    "with_transaction",
    "with_transaction_effects",
    "with_transaction_retrying",
    "with_transaction_effects_retrying",
];

struct Nothing;

impl TransactionEffects for Nothing {
    async fn finish(self, _outcome: TransactionOutcome) {}
}

/// The sizes of each runner's future (built, never polled) for a callback returning `[u8; N]`.
fn sizes<const N: usize>(db: &DatabaseConnection, config: &RetryConfig) -> [usize; 4] {
    let plain = with_transaction(db, async |_| Ok::<_, DbError>([0_u8; N]));
    let effects = with_transaction_effects(db, Nothing, async |_, _| Ok::<_, DbError>([0_u8; N]));
    let retried = with_transaction_retrying(
        db,
        config,
        |Attempt { .. }| Box::pin(async { Ok::<_, DbError>([0_u8; N]) }),
        |_: &DbError| false,
    );
    let retried_effects = with_transaction_effects_retrying(
        db,
        config,
        || Nothing,
        |Attempt { .. }| Box::pin(async { Ok::<_, DbError>([0_u8; N]) }),
        |_: &DbError| false,
    );
    [
        size_of_val(&plain),
        size_of_val(&effects),
        size_of_val(&retried),
        size_of_val(&retried_effects),
    ]
}

#[tokio::test]
async fn a_larger_result_grows_each_runner_by_its_own_growth() {
    let db = sqlite_db().await;
    // The deadline's cut is a path of the same future: its type, so its size, has it either way.
    let config = RetryConfig::deadlock();
    let growth = size_of::<Result<[u8; LARGE], DbError>>()
        .checked_sub(size_of::<Result<[u8; SMALL], DbError>>())
        .expect("the larger result is larger");
    assert_eq!(Some(growth), LARGE.checked_sub(SMALL));
    let (small, large) = (sizes::<SMALL>(&db, &config), sizes::<LARGE>(&db, &config));
    for ((runner, small), large) in RUNNERS.into_iter().zip(small).zip(large) {
        let grew = large
            .checked_sub(small)
            .expect("a larger result never shrinks");
        assert!(
            grew <= growth,
            "the result grew by {growth} bytes, {runner}'s future by {grew} ({small} -> {large})"
        );
    }
}
