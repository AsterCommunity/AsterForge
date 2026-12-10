//! The dispatcher's side of [`MailOutboxStore`]: listing due rows, claiming them, and the
//! fenced sent, retry and failed marks. It exists with `runtime-component`, the only way the
//! dispatcher runs (#605).

use aster_forge_db::clock::WaitBound;
use aster_forge_db::lock::KeyOrdered;
use aster_forge_db::transaction;
use aster_forge_utils::time::{LATEST_STORABLE, storable};
use chrono::{DateTime, Duration, Utc};
use sea_orm::{
    ActiveEnum, ColumnTrait, Condition, EntityTrait, QueryFilter, QueryOrder, QuerySelect,
    sea_query::Expr,
};

use super::entity::{ClaimantColumn, Column, Entity, Model};
use super::{MailOutboxStore, MailOutboxStoreError, Result, database};
use crate::outbox::{MailOutboxClaim, MailOutboxMark};
use crate::{MailOutboxStatus, StoredMailPayload};

/// What a dispatcher's claim holds: the row and the `state_version` the claim set. Sent,
/// retry and failed marks match both and move the version on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClaimFence {
    pub(super) id: i64,
    pub(super) state_version: i64,
}

impl ClaimFence {
    /// The rows a fenced mark may write: this row, still at this claim's version.
    fn held(self) -> Condition {
        Condition::all()
            .add(Column::Id.eq(self.id))
            .add(Column::StateVersion.eq(self.state_version))
    }

    /// The version a fenced mark writes, which ends this claim.
    const fn released(self) -> i64 {
        next_state_version(self.state_version)
    }
}

/// The version after `current`. Fencing needs only that it differs from every version the row
/// had since the claim it replaces, so wrapping at `i64::MAX` is harmless.
pub(super) const fn next_state_version(current: i64) -> i64 {
    current.wrapping_add(1)
}

fn mark(rows_affected: u64) -> MailOutboxMark {
    if rows_affected == 1 {
        MailOutboxMark::Applied
    } else {
        MailOutboxMark::ClaimLost
    }
}

/// What a mark's single fenced `UPDATE` may wait for after the clock was read: a takeover's
/// single-statement claim of the same row.
const MARK_WAIT: WaitBound = WaitBound::RowLocksOf("a dispatcher's claim of the same row");

/// What a claim's single fenced `UPDATE` may wait for after the clock was read: another
/// dispatcher's single-statement claim or mark of the same row, each holding the row only for
/// its own statement.
const CLAIM_WAIT: WaitBound =
    WaitBound::RowLocksOf("another dispatcher's claim or mark of the same row");

impl MailOutboxStore {
    /// The rows due now (and the processing rows past their claim deadline), at most `limit`,
    /// oldest first: the listing step of a dispatch, dated by a clock reading taken now.
    pub(crate) async fn list_due(&self, limit: u64) -> Result<Vec<Model>> {
        let now = self
            .clock
            .now_unlocked(WaitBound::NoLock)
            .map_err(MailOutboxStoreError::Clock)?;
        self.list_claimable(now, limit).await
    }

    /// The dispatcher's clock now, for a claim's window left right before its send.
    pub(crate) fn now(&self) -> Result<DateTime<Utc>> {
        self.clock
            .now_unlocked(WaitBound::NoLock)
            .map_err(MailOutboxStoreError::Clock)
    }

    /// Releases a claim the dispatcher never started: due again now, its attempt count and its
    /// last error unchanged (nothing was attempted), if the claim still holds.
    ///
    /// The write goes through [`KeyOrdered`] (#543) in a transaction of its own: the row by the
    /// claim's fence, written again only while the fence holds under its lock. It is one row, so
    /// the order is trivial; the transaction costs a `BEGIN` and a `COMMIT` on a path that runs
    /// only at shutdown and after a failed claim.
    pub(crate) async fn release_unstarted(&self, fence: ClaimFence) -> Result<MailOutboxMark> {
        let now = self.mark_reading()?;
        let released = transaction::with_transaction(&self.db, async |txn| {
            KeyOrdered::rows(Entity::find().filter(fence.held()))
                .recheck(fence.held())
                .update(txn, |update| {
                    update
                        .col_expr(
                            Column::Status,
                            Expr::value(MailOutboxStatus::Retry.to_value()),
                        )
                        .col_expr(Column::NextAttemptAt, Expr::value(now))
                        .col_expr(
                            Column::ProcessingStartedAt,
                            Expr::value(Option::<DateTime<Utc>>::None),
                        )
                        .col_expr(
                            Column::ClaimStaleAt,
                            Expr::value(Option::<DateTime<Utc>>::None),
                        )
                        .col_expr(Column::UpdatedAt, Expr::value(now))
                        .col_expr(Column::StateVersion, Expr::value(fence.released()))
                })
                .await
                .map_err(database)
        })
        .await?;
        Ok(mark(released))
    }

    /// A mark's clock reading: every sent, retry and failed mark is dated when it runs.
    fn mark_reading(&self) -> Result<DateTime<Utc>> {
        self.clock
            .now_unlocked(MARK_WAIT)
            .map_err(MailOutboxStoreError::Clock)
    }

    /// Marks the claimed row sent, dated now.
    pub(crate) async fn mark_sent_now(&self, fence: ClaimFence) -> Result<MailOutboxMark> {
        let now = self.mark_reading()?;
        self.mark_sent(fence, now).await
    }

    /// Schedules the claimed row for another attempt `retry_delay_secs` from now.
    pub(crate) async fn mark_retry_in(
        &self,
        fence: ClaimFence,
        attempt_count: i32,
        retry_delay_secs: i64,
        error_message: &str,
    ) -> Result<MailOutboxMark> {
        let now = self.mark_reading()?;
        // The delay is the retry policy's (at most 30 minutes) or 0, so only a reading within
        // that of the stored range's end can pass it: the retry is capped there, like a claim
        // deadline, instead of failing the write or overflowing.
        let retry_at = now
            .checked_add_signed(Duration::seconds(retry_delay_secs))
            .map_or(LATEST_STORABLE, |at| at.min(LATEST_STORABLE));
        self.mark_retry(fence, attempt_count, now, retry_at, error_message)
            .await
    }

    /// Marks the claimed row permanently failed, dated now.
    pub(crate) async fn mark_failed_now(
        &self,
        fence: ClaimFence,
        attempt_count: i32,
        error_message: &str,
    ) -> Result<MailOutboxMark> {
        let now = self.mark_reading()?;
        self.mark_failed(fence, attempt_count, now, error_message)
            .await
    }

    /// Lists rows that are due, or processing past their claim deadline, at `now`.
    pub(crate) async fn list_claimable(
        &self,
        now: DateTime<Utc>,
        limit: u64,
    ) -> Result<Vec<Model>> {
        Entity::find()
            .filter(claimable_condition(now))
            .order_by_asc(Column::CreatedAt)
            .limit(limit)
            .all(&self.db)
            .await
            .map_err(database)
    }

    /// Claims `listed` for processing for `processing_stale` if it is still claimable and still
    /// carries the state version it was listed with. Returns the row as claimed, the claim's
    /// fence and its deadline, or `None` when another dispatcher claimed or changed the row since
    /// it was listed.
    ///
    /// The claim is one conditional `UPDATE` (#452), fenced on the listed state version like every
    /// mark: two dispatchers claiming the same listed row both match the version, and only the
    /// first to write moves it on. The clock is read just before the statement
    /// ([`CLAIM_WAIT`]), so a claim delayed before it took effect (a pooled connection, the
    /// statement waiting for a mark of the same row) records its claim time and deadline from
    /// before the delay. The dispatcher recomputes the window left from the deadline right
    /// before the send and releases a claim whose rest cannot cover a send and its marks: a
    /// delay never lets a takeover race a send.
    pub(crate) async fn try_claim(
        &self,
        listed: Model,
        processing_stale: std::time::Duration,
    ) -> Result<Option<MailOutboxClaim<Model, ClaimFence>>> {
        let state_version = next_state_version(listed.state_version);
        let now = self
            .clock
            .now_unlocked(CLAIM_WAIT)
            .map_err(MailOutboxStoreError::Clock)?;
        let claim_stale_at = claim_deadline(now, processing_stale);
        aster_forge_db::pause_point!("mail_outbox_claim.read");
        #[expect(
            clippy::disallowed_methods,
            reason = "pending #543 PR3: one outbox row by id, fenced on its state version (the single-statement claim, #603)"
        )]
        let result = Entity::update_many()
            .col_expr(
                Column::Status,
                Expr::value(MailOutboxStatus::Processing.to_value()),
            )
            .col_expr(Column::ProcessingStartedAt, Expr::value(Some(now)))
            .col_expr(Column::ClaimStaleAt, Expr::value(Some(claim_stale_at)))
            .col_expr(Column::UpdatedAt, Expr::value(now))
            .col_expr(Column::StateVersion, Expr::value(state_version))
            // For operators only: the fence is the version alone, so a takeover by this same
            // instance still ends the earlier claim.
            .col_expr(
                Column::ClaimedBy,
                Expr::value(Some(ClaimantColumn(self.instance.clone()))),
            )
            .filter(Column::Id.eq(listed.id))
            .filter(Column::StateVersion.eq(listed.state_version))
            .filter(claimable_condition(now))
            .exec(&self.db)
            .await
            .map_err(database)?;
        if result.rows_affected != 1 {
            return Ok(None);
        }
        aster_forge_db::pause_point!("mail_outbox_claim.committed");
        // The version matched, so every other column still holds what the listing read.
        let fence = ClaimFence {
            id: listed.id,
            state_version,
        };
        Ok(Some(MailOutboxClaim {
            row: Model {
                status: MailOutboxStatus::Processing,
                processing_started_at: Some(now),
                claim_stale_at: Some(claim_stale_at),
                updated_at: now,
                state_version,
                claimed_by: Some(ClaimantColumn(self.instance.clone())),
                ..listed
            },
            fence,
            deadline: claim_stale_at,
        }))
    }

    /// Marks the claimed row as sent and clears its sensitive payload, if the claim still holds.
    pub(crate) async fn mark_sent(
        &self,
        fence: ClaimFence,
        sent_at: DateTime<Utc>,
    ) -> Result<MailOutboxMark> {
        #[expect(
            clippy::disallowed_methods,
            reason = "pending #543 PR3: one outbox row by its claim fence"
        )]
        let result = Entity::update_many()
            .col_expr(
                Column::Status,
                Expr::value(MailOutboxStatus::Sent.to_value()),
            )
            .col_expr(Column::SentAt, Expr::value(Some(sent_at)))
            .col_expr(
                Column::ProcessingStartedAt,
                Expr::value(Option::<DateTime<Utc>>::None),
            )
            .col_expr(
                Column::ClaimStaleAt,
                Expr::value(Option::<DateTime<Utc>>::None),
            )
            .col_expr(Column::LastError, Expr::value(Option::<String>::None))
            .col_expr(
                Column::PayloadJson,
                Expr::value(StoredMailPayload::CLEARED_JSON),
            )
            .col_expr(Column::UpdatedAt, Expr::value(sent_at))
            .col_expr(Column::StateVersion, Expr::value(fence.released()))
            .filter(fence.held())
            .exec(&self.db)
            .await
            .map_err(database)?;
        Ok(mark(result.rows_affected))
    }

    /// Schedules the claimed row for another attempt, if the claim still holds.
    pub(crate) async fn mark_retry(
        &self,
        fence: ClaimFence,
        attempt_count: i32,
        now: DateTime<Utc>,
        next_attempt_at: DateTime<Utc>,
        last_error: &str,
    ) -> Result<MailOutboxMark> {
        #[expect(
            clippy::disallowed_methods,
            reason = "pending #543 PR3: one outbox row by its claim fence"
        )]
        let result = Entity::update_many()
            .col_expr(
                Column::Status,
                Expr::value(MailOutboxStatus::Retry.to_value()),
            )
            .col_expr(Column::AttemptCount, Expr::value(attempt_count))
            .col_expr(Column::NextAttemptAt, Expr::value(next_attempt_at))
            .col_expr(
                Column::ProcessingStartedAt,
                Expr::value(Option::<DateTime<Utc>>::None),
            )
            .col_expr(
                Column::ClaimStaleAt,
                Expr::value(Option::<DateTime<Utc>>::None),
            )
            .col_expr(Column::LastError, Expr::value(Some(last_error)))
            .col_expr(Column::UpdatedAt, Expr::value(now))
            .col_expr(Column::StateVersion, Expr::value(fence.released()))
            .filter(fence.held())
            .exec(&self.db)
            .await
            .map_err(database)?;
        Ok(mark(result.rows_affected))
    }

    /// Marks the claimed row as permanently failed and clears its sensitive payload, if the
    /// claim still holds.
    pub(crate) async fn mark_failed(
        &self,
        fence: ClaimFence,
        attempt_count: i32,
        failed_at: DateTime<Utc>,
        last_error: &str,
    ) -> Result<MailOutboxMark> {
        #[expect(
            clippy::disallowed_methods,
            reason = "pending #543 PR3: one outbox row by its claim fence"
        )]
        let result = Entity::update_many()
            .col_expr(
                Column::Status,
                Expr::value(MailOutboxStatus::Failed.to_value()),
            )
            .col_expr(Column::AttemptCount, Expr::value(attempt_count))
            .col_expr(Column::NextAttemptAt, Expr::value(failed_at))
            .col_expr(
                Column::ProcessingStartedAt,
                Expr::value(Option::<DateTime<Utc>>::None),
            )
            .col_expr(
                Column::ClaimStaleAt,
                Expr::value(Option::<DateTime<Utc>>::None),
            )
            .col_expr(Column::LastError, Expr::value(Some(last_error)))
            .col_expr(
                Column::PayloadJson,
                Expr::value(StoredMailPayload::CLEARED_JSON),
            )
            .col_expr(Column::UpdatedAt, Expr::value(failed_at))
            .col_expr(Column::StateVersion, Expr::value(fence.released()))
            .filter(fence.held())
            .exec(&self.db)
            .await
            .map_err(database)?;
        Ok(mark(result.rows_affected))
    }
}

/// The deadline of a claim made at `now` by a dispatcher whose takeover window is
/// `processing_stale`, checked by the shared [`storable`] (microseconds, never inside a leap
/// second). A window reaching past the latest time every backend stores ([`LATEST_STORABLE`]) is
/// capped there, which leaves the row claimed.
pub(super) fn claim_deadline(
    now: DateTime<Utc>,
    processing_stale: std::time::Duration,
) -> DateTime<Utc> {
    Duration::from_std(processing_stale)
        .ok()
        .and_then(|window| now.checked_add_signed(window))
        // `now` is a stored reading and the window is not negative, so the capped deadline is in
        // range and outside a leap second: `storable` only truncates it.
        .and_then(|deadline| storable(deadline.min(LATEST_STORABLE)).ok())
        .unwrap_or(LATEST_STORABLE)
}

/// The rows a dispatcher may claim at `now`: due pending and retry rows, and processing rows
/// whose claim deadline has passed. A processing row without a deadline is an imported legacy
/// claim, whose dispatcher stopped before the adoption's hard cutover: claimable at once.
fn claimable_condition(now: DateTime<Utc>) -> Condition {
    Condition::any()
        .add(
            Condition::all()
                .add(Column::Status.is_in([MailOutboxStatus::Pending, MailOutboxStatus::Retry]))
                .add(Column::NextAttemptAt.lte(now)),
        )
        .add(
            Condition::all()
                .add(Column::Status.eq(MailOutboxStatus::Processing))
                .add(
                    Condition::any()
                        .add(Column::ClaimStaleAt.lte(now))
                        // TODO(1.0): a processing row without a deadline is one imported from the
                        // legacy `mail_outbox` table; remove when every product has squashed its
                        // migration history and every imported claim has been delivered (#399).
                        .add(Column::ClaimStaleAt.is_null()),
                ),
        )
}
