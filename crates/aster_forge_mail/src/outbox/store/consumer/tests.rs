//! The consumer's test support: one pass with closures for the product side, as the store's
//! tests drive it, and the consumer's own tests.

use std::future::Future;
use std::sync::Arc;

use aster_forge_tasks::TaskWakeup;

use crate::{
    DispatchStats, MailOutboxConsumer, MailOutboxDelivery, MailOutboxDispatchConfig,
    MailOutboxDispatchContext, MailOutboxEntry, MailOutboxHandler, MailOutboxStore,
    MailOutboxStoreError, MailSender,
};

/// The product side of a test pass: closures for the delivery and the two audits, through the
/// real [`MailOutboxConsumer`].
pub(crate) struct ClosureHandler<D, S, F, E> {
    sender: Arc<dyn MailSender>,
    deliver: D,
    on_sent: S,
    on_failed: F,
    error: std::marker::PhantomData<fn() -> E>,
}

impl<D, DF, S, SF, F, FF, E> MailOutboxHandler for ClosureHandler<D, S, F, E>
where
    D: Fn(MailOutboxDelivery<MailOutboxEntry>) -> DF + Send + Sync,
    DF: Future<Output = Result<(), E>> + Send,
    S: Fn(MailOutboxDispatchContext, i32, String) -> SF + Send + Sync,
    SF: Future<Output = ()> + Send,
    F: Fn(MailOutboxDispatchContext, i32, String) -> FF + Send + Sync,
    FF: Future<Output = ()> + Send,
    E: std::error::Error + Send + Sync + 'static,
{
    type Error = E;

    fn sender(&self) -> Arc<dyn MailSender> {
        Arc::clone(&self.sender)
    }

    fn deliver(
        &self,
        delivery: MailOutboxDelivery<MailOutboxEntry>,
    ) -> impl Future<Output = Result<(), E>> + Send {
        (self.deliver)(delivery)
    }

    fn on_sent(
        &self,
        context: MailOutboxDispatchContext,
        attempt_count: i32,
        subject: String,
    ) -> impl Future<Output = ()> + Send {
        (self.on_sent)(context, attempt_count, subject)
    }

    fn on_failed(
        &self,
        context: MailOutboxDispatchContext,
        attempt_count: i32,
        error_message: String,
    ) -> impl Future<Output = ()> + Send {
        (self.on_failed)(context, attempt_count, error_message)
    }
}

/// One deterministic pass of the real dispatcher over `self`
/// ([`MailOutboxConsumer::dispatch_pass`]), with closures for the product side.
pub(crate) trait DispatchPass {
    async fn dispatch_due<D, DF, S, SF, F, FF, E>(
        &self,
        config: &MailOutboxDispatchConfig,
        sender: &Arc<dyn MailSender>,
        deliver: D,
        on_sent: S,
        on_failed: F,
    ) -> Result<DispatchStats, E>
    where
        D: Fn(MailOutboxDelivery<MailOutboxEntry>) -> DF + Send + Sync,
        DF: Future<Output = Result<(), E>> + Send,
        S: Fn(MailOutboxDispatchContext, i32, String) -> SF + Send + Sync,
        SF: Future<Output = ()> + Send,
        F: Fn(MailOutboxDispatchContext, i32, String) -> FF + Send + Sync,
        FF: Future<Output = ()> + Send,
        E: From<MailOutboxStoreError> + std::error::Error + Send + Sync + 'static;
}

impl DispatchPass for MailOutboxStore {
    async fn dispatch_due<D, DF, S, SF, F, FF, E>(
        &self,
        config: &MailOutboxDispatchConfig,
        sender: &Arc<dyn MailSender>,
        deliver: D,
        on_sent: S,
        on_failed: F,
    ) -> Result<DispatchStats, E>
    where
        D: Fn(MailOutboxDelivery<MailOutboxEntry>) -> DF + Send + Sync,
        DF: Future<Output = Result<(), E>> + Send,
        S: Fn(MailOutboxDispatchContext, i32, String) -> SF + Send + Sync,
        SF: Future<Output = ()> + Send,
        F: Fn(MailOutboxDispatchContext, i32, String) -> FF + Send + Sync,
        FF: Future<Output = ()> + Send,
        E: From<MailOutboxStoreError> + std::error::Error + Send + Sync + 'static,
    {
        let handler = ClosureHandler {
            sender: Arc::clone(sender),
            deliver,
            on_sent,
            on_failed,
            error: std::marker::PhantomData::<fn() -> E>,
        };
        MailOutboxConsumer::new(self.clone(), config.clone(), handler, TaskWakeup::default())
            .dispatch_pass()
            .await
            .map_err(E::from)
    }
}
