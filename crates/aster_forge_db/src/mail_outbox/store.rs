//! `SeaORM` entity, enqueue and dispatch store for the shared `aster_forge_mail_outbox` table.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, Duration, Utc};
use sea_orm::sea_query::{Alias, Expr, Query, SimpleExpr};
use sea_orm::{
    ActiveEnum, ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseConnection,
    DatabaseTransaction, EntityTrait, ExprTrait, PaginatorTrait, QueryFilter, QueryOrder,
    QuerySelect, Set,
};

use crate::DbError;
use crate::schema::mail_outbox as names;
use aster_forge_mail::{
    DispatchStats, MailOutboxClaim, MailOutboxDispatchConfig, MailOutboxDispatchContext,
    MailOutboxDispatchRow, MailOutboxStatus, MailSendPolicy, MailSupersede, MailSupersedeKey,
    MailTemplateCode, StoredMailPayload,
};
use aster_forge_metrics::{MailOutboxEvent, MetricsRecorder};
use aster_forge_utils::correlation::CorrelationId;

const MAIL_TEMPLATE_CODE_MAX_BYTES: usize = 64;
const MAIL_OUTBOX_TO_ADDRESS_MAX_LEN: usize = 255;
const MAIL_OUTBOX_TO_NAME_MAX_LEN: usize = 255;

/// The `mail_outbox` entity. Crate-private: products send and dispatch mail through
/// [`MailOutboxDbStore`] and [`enqueue_mail_in`], never through rows.
mod entity {
    use aster_forge_mail::{MailOutboxStatus, MailTemplateCode, StoredMailPayload};
    use sea_orm::entity::prelude::*;

    /// `SeaORM` model for `mail_outbox`.
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_mail_outbox")]
    pub struct Model {
        /// Stable row id.
        #[sea_orm(primary_key)]
        pub id: i64,
        /// Shared Aster mail template code.
        #[sea_orm(column_type = "String(StringLen::N(64))")]
        pub template_code: MailTemplateCode,
        /// Recipient email address.
        #[sea_orm(column_type = "String(StringLen::N(255))")]
        pub to_address: String,
        /// Optional recipient display name.
        #[sea_orm(column_type = "String(StringLen::N(255))")]
        pub to_name: Option<String>,
        /// Stored template payload JSON.
        #[sea_orm(column_type = "Text")]
        pub payload_json: StoredMailPayload,
        /// Dispatch status.
        #[sea_orm(column_type = "String(StringLen::N(16))")]
        pub status: MailOutboxStatus,
        /// Delivery attempt count.
        #[sea_orm(default_value = 0)]
        pub attempt_count: i32,
        /// Next delivery attempt timestamp.
        pub next_attempt_at: DateTimeUtc,
        /// Processing claim timestamp.
        pub processing_started_at: Option<DateTimeUtc>,
        /// Sent timestamp.
        pub sent_at: Option<DateTimeUtc>,
        /// Last delivery error.
        #[sea_orm(column_type = "Text")]
        pub last_error: Option<String>,
        /// Row creation timestamp.
        pub created_at: DateTimeUtc,
        /// Row update timestamp.
        pub updated_at: DateTimeUtc,
        /// Supersede key of a row enqueued with a superseding policy.
        #[sea_orm(column_type = "String(StringLen::N(64))")]
        pub supersede_key: Option<String>,
        /// Correlation id of the request that enqueued the row.
        #[sea_orm(column_type = "String(StringLen::N(64))")]
        pub correlation_id: Option<String>,
        /// Token of the claim that owns a processing row.
        #[sea_orm(column_type = "String(StringLen::N(36))")]
        pub claim_token: Option<String>,
    }

    /// `SeaORM` relation marker; the entity defines no relations.
    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}
pub(crate) use entity::{ActiveModel, Column, Entity, Model};

/// One outbox mail handed to the product's `deliver` callback: what to render and where to
/// send it. It carries no dispatch state; the store owns that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailOutboxMessage {
    /// Stable outbox id, for logs and audits.
    pub id: i64,
    /// Template to render.
    pub template_code: MailTemplateCode,
    /// Recipient address.
    pub to_address: String,
    /// Optional recipient display name.
    pub to_name: Option<String>,
    /// Stored template payload.
    pub payload_json: StoredMailPayload,
    /// Delivery attempts recorded before this one.
    pub attempt_count: i32,
    /// Correlation id of the request that enqueued the mail. A stored value that is not a valid
    /// id is dropped with a warning.
    pub correlation_id: Option<CorrelationId>,
    /// Supersede key, read by the claim.
    supersede_key: Option<String>,
}

impl From<Model> for MailOutboxMessage {
    fn from(row: Model) -> Self {
        let correlation_id = row.correlation_id.as_deref().and_then(|raw| {
            CorrelationId::parse(raw)
                .inspect_err(|error| {
                    tracing::warn!(
                        mail_outbox_id = row.id,
                        %error,
                        "ignoring a stored mail outbox correlation id that is not valid"
                    );
                })
                .ok()
        });
        Self {
            id: row.id,
            template_code: row.template_code,
            to_address: row.to_address,
            to_name: row.to_name,
            payload_json: row.payload_json,
            attempt_count: row.attempt_count,
            correlation_id,
            supersede_key: row.supersede_key,
        }
    }
}

impl MailOutboxDispatchRow for MailOutboxMessage {
    fn id(&self) -> i64 {
        self.id
    }

    fn attempt_count(&self) -> i32 {
        self.attempt_count
    }

    fn template_code(&self) -> &str {
        self.template_code.as_str()
    }

    fn to_address(&self) -> &str {
        &self.to_address
    }

    fn to_name(&self) -> Option<&str> {
        self.to_name.as_deref()
    }

    fn correlation_id(&self) -> Option<CorrelationId> {
        self.correlation_id.clone()
    }
}

/// Product request to enqueue one mail outbox row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailOutboxCreate {
    /// Shared Aster mail template code. Also the supersede purpose.
    pub template_code: MailTemplateCode,
    /// Recipient email address.
    pub to_address: String,
    /// Optional recipient display name.
    pub to_name: Option<String>,
    /// Stored template payload JSON.
    pub payload_json: StoredMailPayload,
    /// Delay and supersession policy.
    pub policy: MailSendPolicy,
    /// Correlation id of the request that triggered the mail, recorded on the row and handed to
    /// the dispatch audit hooks. No other request data is stored in the outbox.
    pub correlation_id: Option<CorrelationId>,
    /// Row creation timestamp; the row becomes due at `now + policy.delay()`.
    pub now: DateTime<Utc>,
}

impl MailOutboxCreate {
    /// Creates an immediate, non-superseding request without a correlation id.
    #[must_use]
    pub const fn new(
        template_code: MailTemplateCode,
        to_address: String,
        to_name: Option<String>,
        payload_json: StoredMailPayload,
        now: DateTime<Utc>,
    ) -> Self {
        Self {
            template_code,
            to_address,
            to_name,
            payload_json,
            policy: MailSendPolicy::IMMEDIATE,
            correlation_id: None,
            now,
        }
    }

    /// Sets the delay and supersession policy.
    #[must_use]
    pub const fn with_policy(mut self, policy: MailSendPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Sets the request correlation id.
    #[must_use]
    pub fn with_correlation_id(mut self, correlation_id: Option<CorrelationId>) -> Self {
        self.correlation_id = correlation_id;
        self
    }
}

/// Internal result of an enqueue. Products must not let it change their public response.
#[derive(Debug, Clone, PartialEq)]
pub struct MailOutboxEnqueued {
    /// The inserted row.
    pub(crate) row: Model,
    /// Number of older unsent rows this enqueue moved to `superseded`.
    pub superseded: u64,
}

impl MailOutboxEnqueued {
    /// Outbox id of the enqueued mail, for logs.
    #[must_use]
    pub const fn id(&self) -> i64 {
        self.row.id
    }

    /// When the enqueued mail becomes due.
    #[must_use]
    pub const fn due_at(&self) -> DateTime<Utc> {
        self.row.next_attempt_at
    }

    /// Whether the enqueue replaced at least one older unsent row.
    #[must_use]
    pub const fn superseded_older(&self) -> bool {
        self.superseded > 0
    }

    /// Records the enqueued and superseded mail outbox metrics for this enqueue.
    ///
    /// [`MailOutboxDbStore::enqueue`] records them itself. Products that enqueue inside their
    /// own transaction with [`enqueue_mail_in`] call this after the commit, so rolled
    /// back enqueues are not counted.
    pub fn record_metrics(&self, metrics: &dyn MetricsRecorder) {
        let template = self.row.template_code.as_str();
        metrics.record_mail_outbox_event(MailOutboxEvent::Enqueued, template, 1);
        if self.superseded > 0 {
            metrics.record_mail_outbox_event(
                MailOutboxEvent::Superseded,
                template,
                self.superseded,
            );
        }
    }
}

/// Proof of one claim: the row id and the random token the claim wrote.
///
/// Every claim writes a new token, so a claim that went stale and was taken over no longer
/// matches; its late outcome transitions update zero rows and cannot overwrite the new owner's
/// state. The token does not depend on clocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailOutboxClaimFence {
    id: i64,
    token: String,
}

impl MailOutboxClaimFence {
    /// The claimed row id.
    #[must_use]
    pub const fn id(&self) -> i64 {
        self.id
    }

    /// The claim token stored on the row.
    #[must_use]
    pub fn token(&self) -> &str {
        &self.token
    }
}

/// What the dispatcher keeps per claimed row: the fence and the template code that labels the
/// row's metrics, without carrying the (possibly large) row itself.
struct DispatchClaim {
    fence: MailOutboxClaimFence,
    template: MailTemplateCode,
}

/// SeaORM-backed mail outbox store.
///
/// The first operation verifies that `mail_outbox` has every column the store reads or writes
/// and fails with [`DbError::SchemaOutdated`] otherwise; call [`Self::verify_schema`] at startup
/// to fail fast. A successful check is remembered for the store and its clones.
#[derive(Clone)]
pub struct MailOutboxDbStore {
    db: DatabaseConnection,
    schema_verified: Arc<AtomicBool>,
    metrics: Option<Arc<dyn MetricsRecorder>>,
}

impl MailOutboxDbStore {
    /// Creates a mail outbox store from a `SeaORM` database connection.
    #[must_use]
    pub fn new(db: DatabaseConnection) -> Self {
        Self {
            db,
            schema_verified: Arc::new(AtomicBool::new(false)),
            metrics: None,
        }
    }

    /// Records `aster.mail.outbox.events` through `metrics`. Labels are the
    /// [`MailOutboxEvent`] and the template code; addresses are never recorded.
    #[must_use]
    pub fn with_metrics(mut self, metrics: Arc<dyn MetricsRecorder>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    /// Returns the underlying database connection.
    #[must_use]
    pub const fn db(&self) -> &DatabaseConnection {
        &self.db
    }

    /// Verifies the `mail_outbox` schema now.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::SchemaOutdated`] with the [`crate::SchemaGap`] (the missing table or
    /// columns, by name), or a database error when the catalog query fails.
    pub async fn verify_schema(&self) -> crate::Result<()> {
        if self.schema_verified.load(Ordering::Acquire) {
            return Ok(());
        }
        if let Some(gap) = crate::schema::missing(&self.db, names::TABLE, names::COLUMNS).await? {
            return Err(DbError::SchemaOutdated(gap));
        }
        self.schema_verified.store(true, Ordering::Release);
        Ok(())
    }

    /// Enqueues one row in its own transaction and records its metrics after the commit.
    ///
    /// The supersession and the insert commit or roll back together. Products that enqueue as
    /// part of their own transaction call [`enqueue_mail_in`] with it instead.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid request or when the database operation fails. An error
    /// does not always mean nothing was enqueued: with [`DbError::CommitOutcomeUnknown`] the
    /// commit may have succeeded (the new row may be deliverable and older rows superseded), so
    /// do not blindly retry the enqueue then.
    pub async fn enqueue(&self, request: MailOutboxCreate) -> crate::Result<MailOutboxEnqueued> {
        self.verify_schema().await?;
        let enqueued = crate::transaction::with_transaction(&self.db, async |txn| {
            enqueue_mail_in(txn, request).await
        })
        .await?;
        if let Some(metrics) = &self.metrics {
            enqueued.record_metrics(metrics.as_ref());
        }
        Ok(enqueued)
    }

    /// Lists rows that are due or stale enough to be reclaimed.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn list_claimable(
        &self,
        now: DateTime<Utc>,
        stale_before: DateTime<Utc>,
        limit: u64,
    ) -> crate::Result<Vec<MailOutboxMessage>> {
        self.verify_schema().await?;
        Ok(list_claimable(&self.db, now, stale_before, limit)
            .await?
            .into_iter()
            .map(MailOutboxMessage::from)
            .collect())
    }

    /// Attempts to claim one row for processing.
    ///
    /// The supersede key is read from the row itself (it never changes after insert). A keyed
    /// row is claimed only while no newer row with its key exists; otherwise it is moved to
    /// `superseded`, including a stale processing row whose earlier claim was lost. The
    /// returned fence is what the `mark_*` transitions require. A deadlock or lock timeout
    /// against a concurrent enqueue is reported as [`MailOutboxClaim::Skipped`]; the row is
    /// listed again on the next pass.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn claim(
        &self,
        id: i64,
        now: DateTime<Utc>,
        stale_before: DateTime<Utc>,
    ) -> crate::Result<MailOutboxClaim<MailOutboxClaimFence>> {
        self.verify_schema().await?;
        let key: Option<Option<String>> = Entity::find_by_id(id)
            .select_only()
            .column(Column::SupersedeKey)
            .into_tuple::<Option<String>>()
            .one(&self.db)
            .await
            .map_err(DbError::from)?;
        let Some(key) = key else {
            return Ok(MailOutboxClaim::Skipped);
        };
        claim_row(&self.db, id, key.as_deref(), now, stale_before).await
    }

    /// Marks a row this claim still owns as sent and clears its sensitive payload.
    ///
    /// Returns `false` without changing the row when the claim no longer owns it (the row was
    /// reclaimed after going stale, or already left `processing`).
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn mark_sent(
        &self,
        fence: &MailOutboxClaimFence,
        sent_at: DateTime<Utc>,
    ) -> crate::Result<bool> {
        mark_sent(&self.db, fence, sent_at).await
    }

    /// Marks a row this claim still owns for retry; `false` when the claim was lost.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn mark_retry(
        &self,
        fence: &MailOutboxClaimFence,
        attempt_count: i32,
        next_attempt_at: DateTime<Utc>,
        last_error: &str,
    ) -> crate::Result<bool> {
        mark_retry(&self.db, fence, attempt_count, next_attempt_at, last_error).await
    }

    /// Marks a row this claim still owns as permanently failed and clears its sensitive
    /// payload; `false` when the claim was lost.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn mark_failed(
        &self,
        fence: &MailOutboxClaimFence,
        attempt_count: i32,
        failed_at: DateTime<Utc>,
        last_error: &str,
    ) -> crate::Result<bool> {
        mark_failed(&self.db, fence, attempt_count, failed_at, last_error).await
    }

    /// Counts pending or retry rows.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn count_active(&self) -> crate::Result<u64> {
        count_active(&self.db).await
    }

    /// Returns how long until the earliest row becomes claimable: a pending or retry row at its
    /// `next_attempt_at`, or a processing row once it goes stale (`processing_stale_secs` after
    /// its claim, the crash-recovery path).
    ///
    /// `None` when no such row exists; zero when one already is claimable (for example a delayed
    /// row that became due after the dispatch pass listed its rows), so an idle-aware scheduler
    /// polls again at its base interval instead of backing off.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn next_due_in(
        &self,
        now: DateTime<Utc>,
        processing_stale_secs: i64,
    ) -> crate::Result<Option<std::time::Duration>> {
        next_due_in(&self.db, now, processing_stale_secs).await
    }

    /// Deletes finished rows (sent, failed or superseded) last changed before `before`.
    ///
    /// Finished rows already have their payload cleared. `updated_at` is the time a row reached
    /// its terminal state for all three (a superseded row has no `sent_at`), so retention keys on
    /// it. Returns the number of rows deleted.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn delete_finished_before(&self, before: DateTime<Utc>) -> crate::Result<u64> {
        let result = Entity::delete_many()
            .filter(Column::Status.is_in([
                MailOutboxStatus::Sent,
                MailOutboxStatus::Failed,
                MailOutboxStatus::Superseded,
            ]))
            .filter(Column::UpdatedAt.lt(before))
            .exec(&self.db)
            .await
            .map_err(DbError::from)?;
        Ok(result.rows_affected)
    }

    /// Runs one shared dispatch pass using the standard database-backed outbox mechanics.
    ///
    /// Forge owns list/claim/supersede/mark/retry/failure persistence for the shared
    /// `mail_outbox` table. Products only provide rendering/delivery and audit hooks, which keeps
    /// every Aster service on the same state machine without copying payload-heavy rows across
    /// persistence callbacks. The returned stats carry [`DispatchStats::next_due_at`] so an
    /// idle-aware scheduler can wake up for delayed rows; failing to read that hint is logged
    /// and leaves it `None` rather than failing a pass that already delivered mail.
    ///
    /// Delivery is at least once. A mail is delivered twice when SMTP accepted it but its
    /// `sent` state was never persisted: either every `mark_sent` retry failed (logged as
    /// `CRITICAL`) or the process stopped before persisting it (nothing is logged then). The row
    /// stays `processing` and is reclaimed after `processing_stale_secs`, unless a newer row with
    /// its supersede key exists, in which case it is superseded instead. Keep that window above
    /// the SMTP timeout plus the mark-sent retry budget. Outcome writes are fenced to their
    /// claim, so a stale claim's late result cannot overwrite a newer claim's state.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn dispatch_due<E, Deliver, DeliverFut, OnSent, OnSentFut, OnFailed, OnFailedFut>(
        &self,
        config: &MailOutboxDispatchConfig,
        deliver: Deliver,
        on_sent: OnSent,
        on_failed: OnFailed,
    ) -> std::result::Result<DispatchStats, E>
    where
        E: From<DbError> + std::fmt::Display,
        Deliver: FnMut(MailOutboxMessage) -> DeliverFut,
        DeliverFut: Future<Output = std::result::Result<String, E>>,
        OnSent: FnMut(MailOutboxDispatchContext, i32, String) -> OnSentFut,
        OnSentFut: Future<Output = ()>,
        OnFailed: FnMut(MailOutboxDispatchContext, i32, String) -> OnFailedFut,
        OnFailedFut: Future<Output = ()>,
    {
        let metrics = self.metrics.as_deref();
        let record = move |event: MailOutboxEvent, template: MailTemplateCode| {
            if let Some(metrics) = metrics {
                metrics.record_mail_outbox_event(event, template.as_str(), 1);
            }
        };
        let mut stats = aster_forge_mail::dispatch_mail_outbox(
            config,
            |batch_size, stale_secs| async move {
                let now = Utc::now();
                let stale_before = now - Duration::seconds(stale_secs);
                self.list_claimable(now, stale_before, batch_size)
                    .await
                    .map_err(E::from)
            },
            |row: &MailOutboxMessage| {
                let id = row.id;
                let template = row.template_code;
                let supersede_key = row.supersede_key.clone();
                async move {
                    let now = Utc::now();
                    let stale_before = now - Duration::seconds(config.processing_stale_secs);
                    // The listed row's key comes from the database and never changes.
                    let claim =
                        claim_row(&self.db, id, supersede_key.as_deref(), now, stale_before)
                            .await
                            .map_err(E::from)?;
                    Ok(match claim {
                        MailOutboxClaim::Claimed(fence) => {
                            MailOutboxClaim::Claimed(DispatchClaim { fence, template })
                        }
                        MailOutboxClaim::Superseded => {
                            record(MailOutboxEvent::Superseded, template);
                            MailOutboxClaim::Superseded
                        }
                        MailOutboxClaim::Skipped => MailOutboxClaim::Skipped,
                    })
                }
            },
            deliver,
            |claim: &DispatchClaim, _attempt| {
                let fence = claim.fence.clone();
                let template = claim.template;
                async move {
                    let updated = self.mark_sent(&fence, Utc::now()).await.map_err(E::from)?;
                    if updated {
                        record(MailOutboxEvent::Sent, template);
                    }
                    Ok(updated)
                }
            },
            |claim: &DispatchClaim, attempt_count, retry_delay_secs, error_message| {
                let fence = claim.fence.clone();
                let template = claim.template;
                async move {
                    let retry_at = Utc::now() + Duration::seconds(retry_delay_secs);
                    let updated = self
                        .mark_retry(&fence, attempt_count, retry_at, &error_message)
                        .await
                        .map_err(E::from)?;
                    if updated {
                        record(MailOutboxEvent::Retried, template);
                    }
                    Ok(updated)
                }
            },
            |claim: &DispatchClaim, attempt_count, error_message| {
                let fence = claim.fence.clone();
                let template = claim.template;
                async move {
                    let updated = self
                        .mark_failed(&fence, attempt_count, Utc::now(), &error_message)
                        .await
                        .map_err(E::from)?;
                    if updated {
                        record(MailOutboxEvent::Failed, template);
                    }
                    Ok(updated)
                }
            },
            on_sent,
            on_failed,
        )
        .await?;
        crate::pause_point!("mail_outbox.before_next_due");
        let now = Utc::now();
        stats.next_due_at = match self.next_due_in(now, config.processing_stale_secs).await {
            Ok(due_in) => due_in.map(|due_in| tokio::time::Instant::now() + due_in),
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "failed to read the next mail outbox due time; the scheduler falls back to its backoff"
                );
                None
            }
        };
        Ok(stats)
    }
}

/// Enqueues one mail outbox row inside the caller's transaction.
///
/// With a superseding policy, older pending or retry rows with the same supersede key are moved
/// to `superseded` first, then the new row is inserted, due at the earlier of `now + delay` and
/// the earliest due time among the rows it replaced. Both steps belong to the transaction, so
/// they commit or roll back together with the product change that triggered the mail; taking a
/// [`DatabaseTransaction`] makes an autocommit call, which could leave a deliverable row behind
/// a failed supersession, impossible to write. Locking the older rows before inserting keeps the
/// lock order the same as the dispatcher's claim (older row, then the newer-row range), so the
/// two never deadlock on `MySQL`.
///
/// An autocommit connection does not compile:
///
/// ```compile_fail
/// async fn misuse(db: &sea_orm::DatabaseConnection, request: aster_forge_db::MailOutboxCreate) {
///     let _ = aster_forge_db::enqueue_mail_in(db, request).await;
/// }
/// ```
///
/// # Errors
///
/// Returns an error for an invalid request (empty or oversized address, invalid address on a
/// superseding policy) or when the database operation fails.
pub async fn enqueue_mail_in(
    txn: &DatabaseTransaction,
    request: MailOutboxCreate,
) -> crate::Result<MailOutboxEnqueued> {
    validate_create(&request)?;
    let delay = Duration::from_std(request.policy.delay())
        .map_err(|_| DbError::non_retryable("mail outbox send delay is out of range"))?;
    let mut next_attempt_at = request
        .now
        .checked_add_signed(delay)
        .ok_or_else(|| DbError::non_retryable("mail outbox send delay is out of range"))?;
    let supersede_key = match request.policy.supersede() {
        MailSupersede::Never => None,
        MailSupersede::ReplaceUnsent => Some(
            MailSupersedeKey::new(request.template_code.as_str(), &request.to_address)
                .map_err(|error| DbError::non_retryable(format!("mail outbox {error}")))?
                .into_string(),
        ),
    };

    let mut superseded = 0;
    if let Some(key) = &supersede_key {
        let earliest: Option<DateTime<Utc>> = Entity::find()
            .select_only()
            .column_as(Expr::col(Column::NextAttemptAt).min(), "earliest")
            .filter(Column::SupersedeKey.eq(key.as_str()))
            .filter(Column::Status.is_in(supersedable_statuses()))
            .into_tuple::<Option<DateTime<Utc>>>()
            .one(txn)
            .await
            .map_err(DbError::from)?
            .flatten();
        if let Some(earliest) = earliest {
            next_attempt_at = Ord::min(next_attempt_at, Ord::max(earliest, request.now));
        }
        crate::pause_point!("mail_outbox.before_supersede");
        superseded = supersede_rows(
            txn,
            Condition::all()
                .add(Column::SupersedeKey.eq(key.as_str()))
                .add(Column::Status.is_in(supersedable_statuses())),
            request.now,
        )
        .await?;
    }

    let row = ActiveModel {
        template_code: Set(request.template_code),
        to_address: Set(request.to_address),
        to_name: Set(request.to_name),
        payload_json: Set(request.payload_json),
        status: Set(MailOutboxStatus::Pending),
        attempt_count: Set(0),
        next_attempt_at: Set(next_attempt_at),
        processing_started_at: Set(None),
        sent_at: Set(None),
        last_error: Set(None),
        created_at: Set(request.now),
        updated_at: Set(request.now),
        supersede_key: Set(supersede_key),
        correlation_id: Set(request.correlation_id.map(CorrelationId::into_string)),
        claim_token: Set(None),
        ..Default::default()
    }
    .insert(txn)
    .await
    .map_err(DbError::from)?;
    crate::pause_point!("mail_outbox.after_insert");
    Ok(MailOutboxEnqueued { row, superseded })
}

const fn supersedable_statuses() -> [MailOutboxStatus; 2] {
    [MailOutboxStatus::Pending, MailOutboxStatus::Retry]
}

/// Moves the rows matching `condition` to `superseded` and clears their payload.
///
/// Callers restrict `condition` to rows that may be superseded: pending or retry rows, or a
/// stale processing row on the claim path.
async fn supersede_rows<C>(db: &C, condition: Condition, now: DateTime<Utc>) -> crate::Result<u64>
where
    C: ConnectionTrait,
{
    let result = Entity::update_many()
        .col_expr(
            Column::Status,
            Expr::value(MailOutboxStatus::Superseded.to_value()),
        )
        .col_expr(
            Column::PayloadJson,
            Expr::value(StoredMailPayload::CLEARED_JSON),
        )
        .col_expr(
            Column::ProcessingStartedAt,
            Expr::value(Option::<DateTime<Utc>>::None),
        )
        .col_expr(Column::ClaimToken, Expr::value(Option::<String>::None))
        .col_expr(Column::UpdatedAt, Expr::value(now))
        .filter(condition)
        .exec(db)
        .await
        .map_err(DbError::from)?;
    Ok(result.rows_affected)
}

async fn claim_row<C>(
    db: &C,
    id: i64,
    supersede_key: Option<&str>,
    now: DateTime<Utc>,
    stale_before: DateTime<Utc>,
) -> crate::Result<MailOutboxClaim<MailOutboxClaimFence>>
where
    C: ConnectionTrait,
{
    crate::pause_point!("mail_outbox.before_claim");
    match claim_row_once(db, id, supersede_key, now, stale_before).await {
        Err(error)
            if error
                .database_error_kind()
                .is_some_and(crate::DatabaseErrorKind::is_transient_locking) =>
        {
            // A concurrent enqueue holds the row or its key range; the row is listed again on
            // the next pass, so one contended row does not fail the whole pass.
            tracing::debug!(
                mail_outbox_id = id,
                error = %error,
                "mail outbox claim lost a lock wait to a concurrent enqueue; skipped this pass"
            );
            Ok(MailOutboxClaim::Skipped)
        }
        result => result,
    }
}

async fn claim_row_once<C>(
    db: &C,
    id: i64,
    supersede_key: Option<&str>,
    now: DateTime<Utc>,
    stale_before: DateTime<Utc>,
) -> crate::Result<MailOutboxClaim<MailOutboxClaimFence>>
where
    C: ConnectionTrait,
{
    let fence = MailOutboxClaimFence {
        id,
        token: aster_forge_utils::id::new_uuid(),
    };
    let Some(key) = supersede_key else {
        return Ok(if try_claim(db, &fence, now, stale_before, None).await? {
            MailOutboxClaim::Claimed(fence)
        } else {
            MailOutboxClaim::Skipped
        });
    };
    // The newer-row condition is part of the fenced claim statement itself, so a newer row
    // committed at any point before this claim (even one whose own enqueue could not see this
    // row) prevents it. That includes a stale processing row: its earlier claim never recorded
    // a send, and the newer row supersedes it, so reclaiming it would deliver outdated mail.
    if try_claim(
        db,
        &fence,
        now,
        stale_before,
        Some(newer_row_exists(key, id).not()),
    )
    .await?
    {
        return Ok(MailOutboxClaim::Claimed(fence));
    }
    let superseded = supersede_rows(
        db,
        Condition::all()
            .add(Column::Id.eq(id))
            .add(newer_row_exists(key, id))
            .add(
                Condition::any()
                    .add(Column::Status.is_in(supersedable_statuses()))
                    .add(
                        Condition::all()
                            .add(Column::Status.eq(MailOutboxStatus::Processing))
                            .add(Column::ProcessingStartedAt.lte(stale_before)),
                    ),
            ),
        now,
    )
    .await?;
    Ok(if superseded == 1 {
        MailOutboxClaim::Superseded
    } else {
        MailOutboxClaim::Skipped
    })
}

fn owned_by(fence: &MailOutboxClaimFence) -> Condition {
    Condition::all()
        .add(Column::Id.eq(fence.id))
        .add(Column::Status.eq(MailOutboxStatus::Processing))
        .add(Column::ClaimToken.eq(fence.token.as_str()))
}

/// `EXISTS` a row with `key` and an id above `id`.
///
/// The subquery reads the table being updated, which `MySQL` only accepts through a
/// materialized derived table; `LIMIT 1` keeps the optimizer from merging it back.
pub(super) fn newer_row_exists(key: &str, id: i64) -> SimpleExpr {
    let newer = Query::select()
        .column(Column::Id)
        .from(Entity)
        .and_where(Expr::col(Column::SupersedeKey).eq(key))
        .and_where(Expr::col(Column::Id).gt(id))
        .limit(1)
        .to_owned();
    Expr::exists(
        Query::select()
            .expr(Expr::val(1))
            .from_subquery(newer, Alias::new("newer_mail_outbox"))
            .to_owned(),
    )
}

async fn next_due_in<C>(
    db: &C,
    now: DateTime<Utc>,
    processing_stale_secs: i64,
) -> crate::Result<Option<std::time::Duration>>
where
    C: ConnectionTrait,
{
    let earliest_due: Option<DateTime<Utc>> = Entity::find()
        .select_only()
        .column_as(Expr::col(Column::NextAttemptAt).min(), "earliest")
        .filter(Column::Status.is_in(supersedable_statuses()))
        .into_tuple::<Option<DateTime<Utc>>>()
        .one(db)
        .await
        .map_err(DbError::from)?
        .flatten();
    let earliest_claim: Option<DateTime<Utc>> = Entity::find()
        .select_only()
        .column_as(Expr::col(Column::ProcessingStartedAt).min(), "earliest")
        .filter(Column::Status.eq(MailOutboxStatus::Processing))
        .into_tuple::<Option<DateTime<Utc>>>()
        .one(db)
        .await
        .map_err(DbError::from)?
        .flatten();
    // A processing row becomes claimable again once it is stale.
    let earliest_stale = earliest_claim
        .and_then(|claimed| claimed.checked_add_signed(Duration::seconds(processing_stale_secs)));
    let earliest = match (earliest_due, earliest_stale) {
        (Some(due), Some(stale)) => Some(Ord::min(due, stale)),
        (due, stale) => due.or(stale),
    };
    // A row that is already claimable reports zero rather than being skipped.
    Ok(earliest.map(|earliest| (earliest - now).to_std().unwrap_or_default()))
}

async fn list_claimable<C>(
    db: &C,
    now: DateTime<Utc>,
    stale_before: DateTime<Utc>,
    limit: u64,
) -> crate::Result<Vec<Model>>
where
    C: ConnectionTrait,
{
    Entity::find()
        .filter(claimable_condition(now, stale_before))
        .order_by_asc(Column::CreatedAt)
        .limit(limit)
        .all(db)
        .await
        .map_err(DbError::from)
}

async fn try_claim<C>(
    db: &C,
    fence: &MailOutboxClaimFence,
    now: DateTime<Utc>,
    stale_before: DateTime<Utc>,
    extra: Option<SimpleExpr>,
) -> crate::Result<bool>
where
    C: ConnectionTrait,
{
    let mut update = Entity::update_many()
        .col_expr(
            Column::Status,
            Expr::value(MailOutboxStatus::Processing.to_value()),
        )
        .col_expr(Column::ProcessingStartedAt, Expr::value(Some(now)))
        .col_expr(Column::ClaimToken, Expr::value(Some(fence.token.clone())))
        .col_expr(Column::UpdatedAt, Expr::value(now))
        .filter(Column::Id.eq(fence.id))
        .filter(claimable_condition(now, stale_before));
    if let Some(extra) = extra {
        update = update.filter(extra);
    }
    let result = update.exec(db).await.map_err(DbError::from)?;
    Ok(result.rows_affected == 1)
}

async fn mark_sent<C>(
    db: &C,
    fence: &MailOutboxClaimFence,
    sent_at: DateTime<Utc>,
) -> crate::Result<bool>
where
    C: ConnectionTrait,
{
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
        .col_expr(Column::ClaimToken, Expr::value(Option::<String>::None))
        .col_expr(Column::LastError, Expr::value(Option::<String>::None))
        .col_expr(
            Column::PayloadJson,
            Expr::value(StoredMailPayload::CLEARED_JSON),
        )
        .col_expr(Column::UpdatedAt, Expr::value(sent_at))
        .filter(owned_by(fence))
        .exec(db)
        .await
        .map_err(DbError::from)?;
    Ok(result.rows_affected == 1)
}

async fn mark_retry<C>(
    db: &C,
    fence: &MailOutboxClaimFence,
    attempt_count: i32,
    next_attempt_at: DateTime<Utc>,
    last_error: &str,
) -> crate::Result<bool>
where
    C: ConnectionTrait,
{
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
        .col_expr(Column::ClaimToken, Expr::value(Option::<String>::None))
        .col_expr(Column::LastError, Expr::value(Some(last_error)))
        .col_expr(Column::UpdatedAt, Expr::value(Utc::now()))
        .filter(owned_by(fence))
        .exec(db)
        .await
        .map_err(DbError::from)?;
    Ok(result.rows_affected == 1)
}

async fn mark_failed<C>(
    db: &C,
    fence: &MailOutboxClaimFence,
    attempt_count: i32,
    failed_at: DateTime<Utc>,
    last_error: &str,
) -> crate::Result<bool>
where
    C: ConnectionTrait,
{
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
        .col_expr(Column::ClaimToken, Expr::value(Option::<String>::None))
        .col_expr(Column::LastError, Expr::value(Some(last_error)))
        .col_expr(
            Column::PayloadJson,
            Expr::value(StoredMailPayload::CLEARED_JSON),
        )
        .col_expr(Column::UpdatedAt, Expr::value(failed_at))
        .filter(owned_by(fence))
        .exec(db)
        .await
        .map_err(DbError::from)?;
    Ok(result.rows_affected == 1)
}

async fn count_active<C>(db: &C) -> crate::Result<u64>
where
    C: ConnectionTrait,
{
    Entity::find()
        .filter(Column::Status.is_in([MailOutboxStatus::Pending, MailOutboxStatus::Retry]))
        .count(db)
        .await
        .map_err(DbError::from)
}

fn claimable_condition(now: DateTime<Utc>, stale_before: DateTime<Utc>) -> Condition {
    Condition::any()
        .add(
            Condition::all()
                .add(Column::Status.is_in([MailOutboxStatus::Pending, MailOutboxStatus::Retry]))
                .add(Column::NextAttemptAt.lte(now)),
        )
        .add(
            Condition::all()
                .add(Column::Status.eq(MailOutboxStatus::Processing))
                .add(Column::ProcessingStartedAt.lte(stale_before)),
        )
}

fn validate_create(request: &MailOutboxCreate) -> crate::Result<()> {
    validate_non_empty("mail outbox recipient address", &request.to_address)?;
    validate_max_len(
        "mail outbox recipient address",
        &request.to_address,
        MAIL_OUTBOX_TO_ADDRESS_MAX_LEN,
    )?;
    if let Some(to_name) = &request.to_name {
        validate_max_len(
            "mail outbox recipient name",
            to_name,
            MAIL_OUTBOX_TO_NAME_MAX_LEN,
        )?;
    }
    validate_max_len(
        "mail outbox template code",
        request.template_code.as_str(),
        MAIL_TEMPLATE_CODE_MAX_BYTES,
    )
}

fn validate_non_empty(name: &str, value: &str) -> crate::Result<()> {
    if value.trim().is_empty() {
        return Err(DbError::non_retryable(format!("{name} must not be empty")));
    }
    Ok(())
}

fn validate_max_len(name: &str, value: &str, max_len: usize) -> crate::Result<()> {
    if value.len() > max_len {
        return Err(DbError::non_retryable(format!(
            "{name} must be at most {max_len} bytes"
        )));
    }
    Ok(())
}
