//! The scheduled task catalog for product tests (feature `test-support`).
//!
//! Production code reaches the catalog only through [`ScheduledTaskStore`](crate::ScheduledTaskStore)
//! and the scheduled runtime. A product test also needs to observe what a runtime did (whether a
//! task ran, which instance holds its claim) without reading the crate-private table, and to
//! record a run without a runtime ([`ScheduledTaskDbStore::record_run`]).

#![expect(clippy::map_err_ignore, reason = "test code: a panic fails the test")]

use std::time::Duration;

use aster_forge_db::DbError;
use aster_forge_runtime::FencedWrite;
use aster_forge_utils::id::RuntimeId;
use chrono::{DateTime, Utc};
use sea_orm::EntityTrait;

use super::entity::{Entity, Model};
use super::{Result, ScheduledTaskDbStore};
use crate::scheduled::schedule::{
    ScheduledTaskCatalogEntry, ScheduledTaskClaim, ScheduledTaskClaimRequest,
    ScheduledTaskCompletion, ScheduledTaskStore as _,
};
use crate::{ScheduledRunOutcome, ScheduledTaskKey};

/// The interval [`ScheduledTaskDbStore::record_run`] completes a run with.
const RECORDED_RUN_INTERVAL: Duration = Duration::from_secs(1);

/// One catalogued scheduled task as [`ScheduledTaskDbStore::find`] reads it (feature
/// `test-support`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledTaskSnapshot {
    /// The task's namespace and name.
    pub key: ScheduledTaskKey,
    /// Operator-facing display name.
    pub display_name: String,
    /// When the task is next due.
    pub next_run_at: DateTime<Utc>,
    /// The claim the row holds, live or expired: equal to the [`ScheduledTaskClaim`] the claim
    /// returned, with `claim_expires_at` moved on by any renewal. `None` once the claim was
    /// completed or released, and before the first claim.
    pub claim: Option<ScheduledTaskClaim>,
    /// When the task was last claimed.
    pub last_claimed_at: Option<DateTime<Utc>>,
    /// When a claim of the task last completed: advances each time a runtime runs the task.
    pub last_finished_at: Option<DateTime<Utc>>,
}

/// Test support (feature `test-support`): enable the feature in `[dev-dependencies]` only.
impl ScheduledTaskDbStore {
    /// The catalog row of `key`, or `None` when the task was never ensured. Reads through the
    /// store's connection, outside any transaction.
    ///
    /// # Errors
    ///
    /// [`ScheduledTaskStoreError::Database`](super::ScheduledTaskStoreError::Database) when the
    /// query fails or the stored claim owner is not a runtime id (a value written outside the
    /// store).
    pub async fn find(&self, key: &ScheduledTaskKey) -> Result<Option<ScheduledTaskSnapshot>> {
        let Some(model) = Entity::find_by_id(key.id())
            .one(&self.db)
            .await
            .map_err(DbError::from)?
        else {
            return Ok(None);
        };
        Ok(Some(snapshot(key, model)?))
    }

    /// Records one finished run of `entry`'s task with `outcome`, through the store's own writes,
    /// as a runner would: ensures the task (catalogued with `entry`'s display name), claims it for
    /// a new runtime id, and completes the claim, the run started and finished at the store's
    /// reading and the next one due a second later. The status and events are
    /// then what that run leaves. [`FencedWrite::Fenced`], with nothing recorded, when the task
    /// is not due (a run recorded less than a second before, by the store's clock: a test that
    /// records another run of the same task moves its clock on first) or another claim holds it.
    ///
    /// # Errors
    ///
    /// The ensure's, the claim's and the completion's
    /// [`ScheduledTaskStoreError`](super::ScheduledTaskStoreError).
    pub async fn record_run(
        &self,
        entry: ScheduledTaskCatalogEntry<'_>,
        outcome: ScheduledRunOutcome,
    ) -> Result<FencedWrite> {
        self.ensure_scheduled_task(entry).await?;
        let owner_id = RuntimeId::generate();
        let Some(claim) = self
            .claim_scheduled_task(ScheduledTaskClaimRequest {
                key: entry.key,
                owner_id: &owner_id,
                // Completed at once: the TTL only has to outlast this call.
                claim_ttl: Duration::from_mins(1),
            })
            .await?
        else {
            return Ok(FencedWrite::Fenced);
        };
        let at = claim.claimed_at;
        self.complete_scheduled_task(ScheduledTaskCompletion {
            claim,
            outcome,
            started_at: at,
            finished_at: at,
            interval: RECORDED_RUN_INTERVAL,
        })
        .await
    }
}

fn snapshot(key: &ScheduledTaskKey, model: Model) -> Result<ScheduledTaskSnapshot> {
    let claim = match (
        model.claim_owner_id.as_deref(),
        model.claim_expires_at,
        model.last_claimed_at,
    ) {
        (Some(owner_id), Some(claim_expires_at), Some(claimed_at)) => Some(ScheduledTaskClaim {
            key: key.clone(),
            owner_id: RuntimeId::parse(owner_id).map_err(|_| {
                DbError::from(sea_orm::DbErr::Type(
                    "a scheduled task claim owner is not a runtime id".to_owned(),
                ))
            })?,
            scheduled_at: model.next_run_at,
            claimed_at,
            claim_expires_at,
        }),
        _ => None,
    };
    Ok(ScheduledTaskSnapshot {
        key: key.clone(),
        display_name: model.display_name,
        next_run_at: model.next_run_at,
        claim,
        last_claimed_at: model.last_claimed_at,
        last_finished_at: model.last_finished_at,
    })
}
