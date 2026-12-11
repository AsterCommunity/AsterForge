//! A claimed row's delivery, and the claim's record of its send.

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use aster_forge_utils::idempotency_key::IdempotencyKey;

use super::MailOutboxDispatchRow;
use crate::{MailDeliveryError, MailRecipient, MailRuntimeSettings, MailSender, RenderedMail};

/// One claimed row handed to [`MailOutboxHandler::deliver`](crate::MailOutboxHandler::deliver)
/// by the outbox's dispatcher: the row, and the only way to send it.
///
/// [`Self::send`] sends the rendered mail to the row's recipient through the dispatch's sender,
/// carrying the row's idempotency key, and records the send in this delivery's slot. The
/// dispatcher creates a fresh slot for every claim and keeps the only other handle to it, so the
/// slot is the claim's identity; nothing outside the crate can name, copy or fill it except this
/// delivery's `send`. That record is the only thing that makes the attempt a success: the
/// dispatcher reads its own slot after `deliver` ends, however `deliver` ends, and in the same
/// step closes it (a pass cancelled while `deliver` runs closes it too). Nothing a `deliver` returns or keeps can stand in for it. Once the slot is
/// closed, the delivery can no longer start a send: a delivery kept past its claim (stashed for
/// a later row, or moved into a spawned task that outlives the send timeout) is refused with
/// [`MailDeliveryError::ClaimEnded`] and sends nothing, so it can neither duplicate a row that
/// is already due again nor fill another claim's slot. A send that started before the claim
/// ended cannot be recalled: when it completes after the dispatcher gave up, its mail went out
/// although the attempt was counted as failed, and the retry sends it again (delivery stays at
/// least once). A `deliver` that returns `Ok(())` without sending this delivery is a
/// failed attempt, so no row is marked sent unless its own mail went out, and every message of an
/// outbox row has the row's `Message-ID` ([`crate::MailMessage::message_id`], stable while the
/// sender address is unchanged). Once the send succeeded, the attempt counts as sent even when
/// `deliver` then returns an error or runs past the send timeout: work after the send never makes
/// the dispatcher schedule a retry that sends the mail again.
///
/// Only the dispatcher creates a delivery:
///
/// ```compile_fail,E0624
/// fn forge<R: aster_forge_mail::MailOutboxDispatchRow>(
///     row: R,
///     sender: std::sync::Arc<dyn aster_forge_mail::MailSender>,
/// ) -> aster_forge_mail::MailOutboxDelivery<R> {
///     aster_forge_mail::MailOutboxDelivery::new(row, sender, Default::default())
/// }
/// ```
///
/// and a delivery cannot be copied, so it is sent at most once:
///
/// ```compile_fail,E0599
/// fn copy<R>(
///     delivery: aster_forge_mail::MailOutboxDelivery<R>,
/// ) -> [aster_forge_mail::MailOutboxDelivery<R>; 2] {
///     let copy = delivery.clone();
///     [delivery, copy]
/// }
/// ```
pub struct MailOutboxDelivery<R> {
    row: R,
    to: MailRecipient,
    idempotency_key: IdempotencyKey,
    sender: Arc<dyn MailSender>,
    /// This claim's slot, filled with the subject by a successful [`Self::send`]: the one record
    /// that this row's mail went out. The dispatcher holds the only other handle and closes it
    /// after `deliver` ends, however it ends (the future may be dropped at the timeout).
    slot: ClaimSlot,
}

/// One claim's record of its send, shared by the dispatcher and the claim's delivery.
#[derive(Clone, Debug, Default)]
pub(super) struct ClaimSlot(Arc<Mutex<SlotState>>);

#[derive(Debug, Default)]
enum SlotState {
    /// The claim is in progress and its mail has not been sent.
    #[default]
    Open,
    /// The claim's mail went out with this subject.
    Sent(String),
    /// The claim's send failed with this error.
    Failed(MailDeliveryError),
    /// The dispatcher ended the claim: no send may start any more.
    Closed,
}

impl ClaimSlot {
    fn state(&self) -> std::sync::MutexGuard<'_, SlotState> {
        // Nothing panics while the lock is held, so a poisoned state is still consistent.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether a send may start: only while the claim is open.
    fn ensure_open(&self) -> Result<(), MailDeliveryError> {
        match *self.state() {
            SlotState::Closed => Err(MailDeliveryError::ClaimEnded),
            SlotState::Open | SlotState::Sent(_) | SlotState::Failed(_) => Ok(()),
        }
    }

    /// Records the outcome of a completed send: the subject it sent, or its error. A send that
    /// completes after the claim was closed is no longer this claim's outcome: the dispatcher
    /// already decided it.
    fn record(&self, outcome: Result<String, MailDeliveryError>) -> bool {
        let mut state = self.state();
        match *state {
            SlotState::Open => {
                *state = match outcome {
                    Ok(subject) => SlotState::Sent(subject),
                    Err(error) => SlotState::Failed(error),
                };
                true
            }
            SlotState::Sent(_) | SlotState::Failed(_) | SlotState::Closed => false,
        }
    }

    /// Closes the slot and returns the outcome of the claim's send (its subject or its error),
    /// or `None` when no send completed.
    fn close(&self) -> Option<Result<String, MailDeliveryError>> {
        // The guard ends with this statement: nothing below needs the lock.
        let outcome = std::mem::replace(&mut *self.state(), SlotState::Closed);
        match outcome {
            SlotState::Sent(subject) => Some(Ok(subject)),
            SlotState::Failed(error) => Some(Err(error)),
            SlotState::Open | SlotState::Closed => None,
        }
    }
}

/// The dispatcher's handle on a claim's slot. The claim ends when the dispatcher reads it
/// ([`Self::end`]), and also when the handle is dropped unread: a dispatch pass cancelled (or
/// unwinding) while `deliver` runs still closes the slot, so a delivery `deliver` moved elsewhere
/// cannot send after the pass is gone.
pub(super) struct ClaimEnd(pub(super) ClaimSlot);

impl ClaimEnd {
    /// Ends the claim: closes the slot and returns the outcome of its send, if one completed.
    pub(super) fn end(&self) -> Option<Result<String, MailDeliveryError>> {
        self.0.close()
    }
}

impl Drop for ClaimEnd {
    fn drop(&mut self) {
        self.0.close();
    }
}

impl<R: MailOutboxDispatchRow> MailOutboxDelivery<R> {
    /// The delivery of `row` through `sender`, reporting a successful send into `slot`, the
    /// claim's fresh slot.
    pub(super) fn new(row: R, sender: Arc<dyn MailSender>, slot: ClaimSlot) -> Self {
        let to = MailRecipient {
            address: row.to_address().to_owned(),
            display_name: row.to_name().map(str::to_owned),
        };
        let idempotency_key = row.idempotency_key().clone();
        Self {
            row,
            to,
            idempotency_key,
            sender,
            slot,
        }
    }
}

impl<R> MailOutboxDelivery<R> {
    /// The claimed row, to render the mail from.
    #[must_use]
    pub const fn row(&self) -> &R {
        &self.row
    }

    /// The same delivery over another representation of the row (the store's model as the
    /// entry the dispatcher hands out).
    #[cfg(feature = "store")]
    pub(crate) fn map<S>(self, convert: impl FnOnce(R) -> S) -> MailOutboxDelivery<S> {
        MailOutboxDelivery {
            row: convert(self.row),
            to: self.to,
            idempotency_key: self.idempotency_key,
            sender: self.sender,
            slot: self.slot,
        }
    }

    /// Sends `rendered` to the row's recipient, from `settings`' sender address and name (as
    /// [`crate::send_rendered_with`] builds it), with the row's idempotency key, and records the
    /// outcome for the dispatcher. A success counts the attempt as sent and passes `rendered`'s
    /// subject to `on_sent`; a failure is what the dispatcher's retry decision reads (permanent
    /// at once, otherwise retried until the retry policy's attempts run out), whatever error
    /// `deliver` then returns.
    ///
    /// # Errors
    ///
    /// [`MailDeliveryError::ClaimEnded`], without sending, when the dispatcher already ended
    /// this delivery's claim; otherwise the sender's [`MailDeliveryError`] when settings are
    /// incomplete, the message is invalid, or delivery fails.
    pub async fn send(
        self,
        settings: &MailRuntimeSettings,
        rendered: RenderedMail,
    ) -> Result<(), MailDeliveryError> {
        self.slot.ensure_open()?;
        let subject = rendered.subject.clone();
        let outcome = crate::sender::send_rendered(
            &self.sender,
            settings,
            self.to,
            rendered,
            Some(self.idempotency_key),
        )
        .await;
        let recorded = self.slot.record(outcome.clone().map(|()| subject));
        if !recorded && outcome.is_ok() {
            aster_forge_logging::warn!(
                "mail outbox send completed after its claim ended; the mail went out, and the \
                 attempt stays counted as failed, so a retry may send it again"
            );
        }
        outcome
    }
}

impl<R: fmt::Debug> fmt::Debug for MailOutboxDelivery<R> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MailOutboxDelivery")
            .field("row", &self.row)
            .field("to", &self.to)
            .field("idempotency_key", &self.idempotency_key)
            .finish_non_exhaustive()
    }
}
