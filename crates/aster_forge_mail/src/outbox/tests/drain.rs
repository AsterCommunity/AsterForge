//! `drain_mail_outbox`: passes until one claims nothing or `drain_max_rounds` passes ran, with
//! the stats of every pass summed and the first error ending the drain.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use std::collections::VecDeque;

use super::ProductError;
use super::{
    DEFAULT_ERROR_MAX_LEN, DispatchStats, MailOutboxDispatchConfig, MailOutboxRetryPolicy,
};
use crate::outbox::drain_mail_outbox;

fn rounds(drain_max_rounds: usize) -> MailOutboxDispatchConfig {
    MailOutboxDispatchConfig::new(
        20,
        drain_max_rounds,
        MailOutboxRetryPolicy::new(3, DEFAULT_ERROR_MAX_LEN).expect("valid retry policy"),
    )
}

/// A pass that claimed `claimed` rows, with every other counter set from it so a sum shows each.
const fn pass(claimed: usize) -> DispatchStats {
    DispatchStats {
        claimed,
        sent: claimed * 2,
        retried: claimed * 3,
        failed: claimed * 5,
        claims_lost: claimed * 7,
    }
}

/// Drains with passes returning `script` in order, and returns the drain's result and how many
/// passes ran.
async fn drain(
    drain_max_rounds: usize,
    script: Vec<Result<DispatchStats, ProductError>>,
) -> (Result<DispatchStats, ProductError>, usize) {
    let mut script = VecDeque::from(script);
    let mut passes = 0;
    let result = drain_mail_outbox(&rounds(drain_max_rounds), || {
        passes += 1;
        let next = script
            .pop_front()
            .expect("the drain ran more passes than scripted");
        async move { next }
    })
    .await;
    (result, passes)
}

#[tokio::test]
async fn the_drain_stops_after_the_first_pass_that_claims_nothing() {
    let (result, passes) = drain(10, vec![Ok(pass(2)), Ok(pass(1)), Ok(pass(0))]).await;
    assert_eq!(passes, 3, "the empty pass ends the drain");
    let mut expected = pass(2);
    expected.merge(pass(1));
    assert_eq!(result.expect("drain"), expected);

    // A pass that claimed nothing but saw takeovers still ends the drain: it claimed nothing.
    let quiet_but_busy = DispatchStats {
        claims_lost: 4,
        ..DispatchStats::default()
    };
    let (result, passes) = drain(10, vec![Ok(quiet_but_busy)]).await;
    assert_eq!(passes, 1);
    assert_eq!(result.expect("drain"), quiet_but_busy);
}

#[tokio::test]
async fn the_drain_stops_at_drain_max_rounds() {
    for max in [1, 2, 3] {
        let (result, passes) = drain(max, vec![Ok(pass(1)); max]).await;
        assert_eq!(passes, max, "exactly drain_max_rounds passes");
        let mut expected = DispatchStats::default();
        for _ in 0..max {
            expected.merge(pass(1));
        }
        assert_eq!(result.expect("drain"), expected);
    }
    // One pass short of the cap claims nothing: the drain ends there, under the cap.
    let (result, passes) = drain(3, vec![Ok(pass(1)), Ok(pass(0))]).await;
    assert_eq!(passes, 2);
    assert_eq!(result.expect("drain"), pass(1));
    // No rounds: no pass at all.
    let (result, passes) = drain(0, Vec::new()).await;
    assert_eq!(passes, 0);
    assert_eq!(result.expect("drain"), DispatchStats::default());
}

#[tokio::test]
async fn every_counter_is_summed_across_passes() {
    let (result, _) = drain(5, vec![Ok(pass(1)), Ok(pass(4)), Ok(pass(0))]).await;
    assert_eq!(
        result.expect("drain"),
        DispatchStats {
            claimed: 5,
            sent: 10,
            retried: 15,
            failed: 25,
            claims_lost: 35,
        }
    );
}

#[tokio::test]
async fn the_first_failed_pass_ends_the_drain_with_its_error() {
    let (result, passes) = drain(
        5,
        vec![Ok(pass(1)), Err(ProductError("pass failed".to_owned()))],
    )
    .await;
    assert_eq!(passes, 2, "no pass runs after the failure");
    assert_eq!(result, Err(ProductError("pass failed".to_owned())));
}
