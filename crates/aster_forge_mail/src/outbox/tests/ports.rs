//! The engine's tests drive it with closures: a fixed dispatcher clock and a [`ClaimPorts`]
//! adapter over the old callback set.

#![expect(clippy::future_not_send, reason = "test code: a panic fails the test")]

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};

use crate::MailSender;
use crate::outbox::dispatch::ClaimPorts;
use crate::outbox::{
    DispatchStats, MailOutboxClaim, MailOutboxDelivery, MailOutboxDispatchConfig,
    MailOutboxDispatchContext, MailOutboxDispatchRow, MailOutboxMark, dispatch_mail_outbox,
};

/// The engine tests' dispatcher clock: it never moves, so a claim's window left is its
/// deadline minus this.
pub(crate) const NOW: DateTime<Utc> = DateTime::UNIX_EPOCH;

/// The deadline of a claim with `window` left at [`NOW`].
pub(crate) fn deadline_in(window: Duration) -> DateTime<Utc> {
    chrono::Duration::from_std(window)
        .ok()
        .and_then(|window| NOW.checked_add_signed(window))
        .unwrap_or(DateTime::<Utc>::MAX_UTC)
}

/// Closures as the engine's ports, the clock fixed at [`NOW`].
struct Closures<D, MS, MR, MF, OS, OF, E> {
    deliver: D,
    mark_sent: MS,
    mark_retry: MR,
    mark_failed: MF,
    on_sent: OS,
    on_failed: OF,
    error: std::marker::PhantomData<fn() -> E>,
}

impl<R, F, D, DF, DE, MS, MSF, MR, MRF, MF, MFF, OS, OSF, OF, OFF, E> ClaimPorts<R, F>
    for Closures<D, MS, MR, MF, OS, OF, E>
where
    E: std::error::Error + 'static,
    DE: std::error::Error + 'static,
    D: Fn(MailOutboxDelivery<R>) -> DF,
    DF: Future<Output = Result<(), DE>>,
    MS: Fn(F, usize) -> MSF,
    MSF: Future<Output = Result<MailOutboxMark, E>>,
    MR: Fn(F, i32, i64, String) -> MRF,
    MRF: Future<Output = Result<MailOutboxMark, E>>,
    MF: Fn(F, i32, String) -> MFF,
    MFF: Future<Output = Result<MailOutboxMark, E>>,
    OS: Fn(MailOutboxDispatchContext, i32, String) -> OSF,
    OSF: Future<Output = ()>,
    OF: Fn(MailOutboxDispatchContext, i32, String) -> OFF,
    OFF: Future<Output = ()>,
{
    type Error = E;
    type DeliverError = DE;

    fn now(&self) -> Result<DateTime<Utc>, E> {
        Ok(NOW)
    }

    fn deliver(&self, delivery: MailOutboxDelivery<R>) -> impl Future<Output = Result<(), DE>> {
        (self.deliver)(delivery)
    }

    fn mark_sent(
        &self,
        fence: F,
        attempt: usize,
    ) -> impl Future<Output = Result<MailOutboxMark, E>> {
        (self.mark_sent)(fence, attempt)
    }

    fn mark_retry(
        &self,
        fence: F,
        attempt_count: i32,
        delay_secs: i64,
        error_message: String,
    ) -> impl Future<Output = Result<MailOutboxMark, E>> {
        (self.mark_retry)(fence, attempt_count, delay_secs, error_message)
    }

    fn mark_failed(
        &self,
        fence: F,
        attempt_count: i32,
        error_message: String,
    ) -> impl Future<Output = Result<MailOutboxMark, E>> {
        (self.mark_failed)(fence, attempt_count, error_message)
    }

    fn on_sent(
        &self,
        context: MailOutboxDispatchContext,
        attempt_count: i32,
        subject: String,
    ) -> impl Future<Output = ()> {
        (self.on_sent)(context, attempt_count, subject)
    }

    fn on_failed(
        &self,
        context: MailOutboxDispatchContext,
        attempt_count: i32,
        error_message: String,
    ) -> impl Future<Output = ()> {
        (self.on_failed)(context, attempt_count, error_message)
    }
}

/// One pass of the engine with closures for the product side and the persistence.
#[expect(
    clippy::too_many_arguments,
    reason = "the engine's whole callback set, as the tests write it"
)]
pub(crate) async fn dispatch<
    R,
    F,
    E,
    List,
    ListFut,
    Claim,
    ClaimFut,
    D,
    DF,
    DE,
    MS,
    MSF,
    MR,
    MRF,
    MF,
    MFF,
    OS,
    OSF,
    OF,
    OFF,
>(
    config: &MailOutboxDispatchConfig,
    sender: &Arc<dyn MailSender>,
    list_claimable: List,
    try_claim: Claim,
    deliver: D,
    mark_sent: MS,
    mark_retry: MR,
    mark_failed: MF,
    on_sent: OS,
    on_failed: OF,
) -> Result<DispatchStats, E>
where
    R: MailOutboxDispatchRow,
    F: Clone,
    E: std::error::Error + 'static,
    DE: std::error::Error + 'static,
    List: FnMut(u64) -> ListFut,
    ListFut: Future<Output = Result<Vec<R>, E>>,
    Claim: FnMut(R, Duration) -> ClaimFut,
    ClaimFut: Future<Output = Result<Option<MailOutboxClaim<R, F>>, E>>,
    D: Fn(MailOutboxDelivery<R>) -> DF,
    DF: Future<Output = Result<(), DE>>,
    MS: Fn(F, usize) -> MSF,
    MSF: Future<Output = Result<MailOutboxMark, E>>,
    MR: Fn(F, i32, i64, String) -> MRF,
    MRF: Future<Output = Result<MailOutboxMark, E>>,
    MF: Fn(F, i32, String) -> MFF,
    MFF: Future<Output = Result<MailOutboxMark, E>>,
    OS: Fn(MailOutboxDispatchContext, i32, String) -> OSF,
    OSF: Future<Output = ()>,
    OF: Fn(MailOutboxDispatchContext, i32, String) -> OFF,
    OFF: Future<Output = ()>,
{
    let ports = Closures {
        deliver,
        mark_sent,
        mark_retry,
        mark_failed,
        on_sent,
        on_failed,
        error: std::marker::PhantomData::<fn() -> E>,
    };
    dispatch_mail_outbox(config, sender, list_claimable, try_claim, &ports).await
}
