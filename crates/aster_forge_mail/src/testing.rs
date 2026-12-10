//! Test support (feature `test-support`): an in-memory [`MailSender`](crate::MailSender).

use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;

use crate::{MailMessage, MailSendResult, MailSendTimeout, MailSender};

/// An in-memory sender that keeps every message it is given. Its send timeout is
/// [`MailSendTimeout::DEFAULT`].
///
/// A cheap handle: clones share one list. A test keeps one clone to read what was sent and gives
/// another to the code under test as an `Arc<dyn MailSender>`; no downcast is needed.
///
/// ```
/// use std::sync::Arc;
/// use aster_forge_mail::MailSender;
/// use aster_forge_mail::testing::MemoryMailSender;
///
/// let mailbox = MemoryMailSender::default();
/// let sender: Arc<dyn MailSender> = mailbox.sender();
/// # let _ = sender;
/// assert!(mailbox.messages().is_empty());
/// ```
#[derive(Clone, Debug, Default)]
pub struct MemoryMailSender {
    outbox: Arc<Mutex<Vec<MailMessage>>>,
}

impl MemoryMailSender {
    /// This sender as the `Arc<dyn MailSender>` the code under test takes, sharing its list.
    #[must_use]
    pub fn sender(&self) -> Arc<dyn MailSender> {
        Arc::new(self.clone())
    }

    /// Every message sent so far, in order.
    #[must_use]
    pub fn messages(&self) -> Vec<MailMessage> {
        self.lock().clone()
    }

    /// The last message sent.
    #[must_use]
    pub fn last_message(&self) -> Option<MailMessage> {
        self.lock().last().cloned()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<MailMessage>> {
        // Nothing panics while the lock is held, so a poisoned list is still consistent.
        self.outbox.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl MailSender for MemoryMailSender {
    async fn send(&self, message: MailMessage) -> MailSendResult<()> {
        self.lock().push(message);
        Ok(())
    }

    fn send_timeout(&self) -> MailSendTimeout {
        MailSendTimeout::DEFAULT
    }
}
