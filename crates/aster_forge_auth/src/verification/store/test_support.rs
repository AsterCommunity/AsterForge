//! Reads of the verification token table for product tests (feature `test-support`).

use chrono::{DateTime, Utc};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};

use aster_forge_db::clock::WaitBound;

use super::{
    CODE, Result, VerificationKind, VerificationPurpose, VerificationStoreError,
    VerificationSubject, VerificationTokenStore, database, live, token,
};

/// One stored token, as [`VerificationTokenStore::list`] reads it (feature `test-support`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationTokenSnapshot {
    /// Whom the token is for.
    pub subject: VerificationSubject,
    /// A link or a code.
    pub kind: VerificationKind,
    /// When the store issued it: the clock reading after the issue's row lock. A placeholder that
    /// an interrupted issue left carries the Unix epoch here (and is never live).
    pub issued_at: DateTime<Utc>,
    /// When it stops verifying.
    pub expires_at: DateTime<Utc>,
    /// When it was consumed; `None` until then.
    pub consumed_at: Option<DateTime<Utc>>,
    /// Attempts left, as stored: 1 for an unused link, a code's remaining attempts. A consumed
    /// code can keep attempts above 0; whether the token still verifies is [`Self::live`].
    pub attempts_left: u8,
    /// Whether it verifies at the store's clock reading taken by the read: unconsumed, unexpired
    /// and with an attempt left, the rule `find_link` and `find_pending` apply.
    pub live: bool,
}

/// Test support (feature `test-support`): enable the feature in `[dev-dependencies]` only.
impl VerificationTokenStore {
    /// Every stored token of `purpose`, live or not, ordered by subject: at most one per
    /// subject, since an issue supersedes the subject's token in place. A test counts the live
    /// ones after a supersede (`iter().filter(|token| token.live).count()`) or reads one
    /// subject's times. Reads through the store's connection, outside any transaction.
    ///
    /// # Errors
    ///
    /// [`VerificationStoreError::Clock`](super::VerificationStoreError::Clock) and
    /// [`VerificationStoreError::Database`](super::VerificationStoreError::Database).
    pub async fn list(
        &self,
        purpose: &VerificationPurpose,
    ) -> Result<Vec<VerificationTokenSnapshot>> {
        let rows = token::Entity::find()
            .filter(token::Column::Purpose.eq(purpose.as_str()))
            .order_by_asc(token::Column::Subject)
            .all(&self.db)
            .await
            .map_err(database)?;
        let now = self
            .clock
            .now_unlocked(WaitBound::NoLock)
            .map_err(VerificationStoreError::Clock)?;
        Ok(rows
            .into_iter()
            .map(|row| VerificationTokenSnapshot {
                live: live(&row, now),
                kind: if row.kind == CODE {
                    VerificationKind::Code
                } else {
                    VerificationKind::Link
                },
                issued_at: row.issued_at,
                expires_at: row.expires_at,
                consumed_at: row.consumed_at,
                attempts_left: u8::try_from(row.attempts_left).unwrap_or(0),
                subject: VerificationSubject::stored(row.subject),
            })
            .collect())
    }
}
