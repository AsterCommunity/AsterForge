//! `MailOutboxDispatchConfig` validates its bounds at construction: a zero batch size or drain
//! round cap starves every delivery or drain, and an unbounded `mark_sent` retry total stretches
//! the takeover window.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use std::time::Duration;

use super::config;
use crate::{
    DEFAULT_ERROR_MAX_LEN, MAIL_OUTBOX_TAKEOVER_MARGIN, MailOutboxDispatchConfig,
    MailOutboxDispatchConfigError, MailOutboxRetryPolicy, MailSendTimeout,
};

fn policy(max_attempts: i32) -> MailOutboxRetryPolicy {
    MailOutboxRetryPolicy::new(max_attempts, DEFAULT_ERROR_MAX_LEN).expect("valid retry policy")
}

/// A batch size of zero lists no row in any pass (delivery never claims) and a drain cap of zero
/// runs no pass; both are refused, while the smallest accepted values and the maximums build.
#[test]
fn zero_batch_size_and_zero_drain_rounds_are_refused() {
    assert_eq!(
        MailOutboxDispatchConfig::new(0, 1, policy(3)),
        Err(MailOutboxDispatchConfigError::ZeroBatchSize)
    );
    assert_eq!(
        MailOutboxDispatchConfig::new(1, 0, policy(3)),
        Err(MailOutboxDispatchConfigError::ZeroDrainRounds)
    );
    for (batch_size, drain_max_rounds) in [(1, 1), (u64::MAX, usize::MAX)] {
        let built = MailOutboxDispatchConfig::new(batch_size, drain_max_rounds, policy(3))
            .expect("accepted bounds");
        assert_eq!(built.batch_size, batch_size);
        assert_eq!(built.drain_max_rounds, drain_max_rounds);
    }
    assert_eq!(
        MailOutboxDispatchConfigError::ZeroBatchSize.to_string(),
        "the mail outbox dispatch batch size must be at least one row"
    );
    assert_eq!(
        MailOutboxDispatchConfigError::ZeroDrainRounds.to_string(),
        "the mail outbox drain must run at least one round"
    );
}

/// The `mark_sent` retry delays may total exactly five minutes, one millisecond more is refused,
/// and a sum that would overflow saturates and is refused as well.
#[test]
fn mark_sent_retry_delays_total_at_most_five_minutes() {
    let base = config();
    let send_timeout = MailSendTimeout::DEFAULT;
    let empty = base
        .clone()
        .mark_sent_retry_delays_ms(&[])
        .expect("no retry delays is accepted");
    assert_eq!(empty.mark_sent_retry_delays_ms, &[] as &[u64]);
    assert_eq!(
        empty.processing_stale(send_timeout) + Duration::from_millis(7_600),
        base.processing_stale(send_timeout),
        "an empty slice removes the default total from the window"
    );
    let exact = base
        .clone()
        .mark_sent_retry_delays_ms(&[100_000, 200_000])
        .expect("exactly five minutes is accepted");
    assert_eq!(
        exact.processing_stale(send_timeout),
        base.processing_stale(send_timeout) - Duration::from_millis(7_600)
            + Duration::from_secs(300)
    );
    for refused in [
        &[300_001_u64][..],
        &[300_000, 1][..],
        &[u64::MAX, 1][..],
        &[u64::MAX, u64::MAX][..],
    ] {
        assert_eq!(
            base.clone().mark_sent_retry_delays_ms(refused),
            Err(MailOutboxDispatchConfigError::MarkSentRetriesTooLong { max_ms: 300_000 }),
            "{refused:?}"
        );
    }
    assert_eq!(
        MailOutboxDispatchConfigError::MarkSentRetriesTooLong { max_ms: 300_000 }.to_string(),
        "the mail outbox mark_sent retry delays may total at most 300000 ms"
    );
    // The cap is far below the margin's effect on the window: the takeover window still derives
    // from the send timeout plus the accepted delays and the fixed margin.
    assert_eq!(
        exact.processing_stale(send_timeout),
        send_timeout.get() + Duration::from_secs(300) + MAIL_OUTBOX_TAKEOVER_MARGIN
    );
}
