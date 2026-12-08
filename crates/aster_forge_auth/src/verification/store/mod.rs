//! The verification token table and its store.

use std::num::NonZeroU32;

use aster_forge_db::DbError;
use aster_forge_db::clock::{Clock, WaitBound};
use aster_forge_db::lock::{self, Locked, LockedOne, LockingSelect as _};
use aster_forge_db::schema::{ForgeStore, ReverseDns, TableSpec, Verified};
use aster_forge_db::transaction::InTransaction;
use aster_forge_utils::time::{TimestampProblem, storable};
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait as _, Condition, DatabaseConnection, EntityTrait as _, QueryFilter as _,
    QueryOrder as _, QuerySelect as _, Set,
};
use zeroize::Zeroizing;

use super::cleanup::delete_fenced;
use super::error::{
    Result, VerificationField, VerificationFieldProblem, VerificationStoreError, invalid,
};
use super::policy::{CodePolicy, Lifetime};
use super::secret::{
    CodeHashKey, IssueId, LinkSecret, MALFORMED_CODE, code_input, fresh_code, generate_code,
    random_hash,
};
use super::subject::{VerificationPurpose, VerificationSubject, VerificationTarget};
use crate::AuthTxn;
use crate::account::stage::{Holder, Token};

pub(crate) mod entity;
#[cfg(feature = "test-support")]
mod test_support;
#[cfg(feature = "test-support")]
pub use test_support::VerificationTokenSnapshot;

use entity as token;

/// The auth domain: the name of its migration set, the prefix of its migration entries
/// (`com.astercosm.forge.auth/<entry>`) and [`VerificationTokenStore`]'s `ForgeStore::DOMAIN`.
/// The MFA tables are their own domain within it (`com.astercosm.forge.auth.mfa`).
pub const DOMAIN: ReverseDns = ReverseDns::new("com.astercosm.forge.auth");

const LINK: &str = "link";
const CODE: &str = "code";

/// What kind of token a pending verification is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum VerificationKind {
    /// A link carrying a [`LinkSecret`].
    Link,
    /// A short code.
    Code,
}

/// An issued link: the secret to mail (shown once), the issue's fence and its expiry. `Debug`
/// hides the secret.
#[derive(Debug)]
pub struct IssuedLink {
    secret: LinkSecret,
    issue_id: IssueId,
    expires_at: DateTime<Utc>,
}

impl IssuedLink {
    /// The secret, for the link.
    #[must_use]
    pub const fn secret(&self) -> &LinkSecret {
        &self.secret
    }

    /// The issue's fence, for the mail's idempotency key.
    #[must_use]
    pub const fn issue_id(&self) -> &IssueId {
        &self.issue_id
    }

    /// When the link stops verifying.
    #[must_use]
    pub const fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }
}

/// An issued code: the digits to send (shown once), the issue's fence and its expiry. `Debug`
/// hides the code, and it is zeroed on drop.
pub struct IssuedCode {
    code: Zeroizing<String>,
    issue_id: IssueId,
    expires_at: DateTime<Utc>,
}

impl IssuedCode {
    /// The code's digits.
    #[must_use]
    pub fn code(&self) -> &str {
        &self.code
    }

    /// The issue's fence, for the mail's idempotency key.
    #[must_use]
    pub const fn issue_id(&self) -> &IssueId {
        &self.issue_id
    }

    /// When the code stops verifying.
    #[must_use]
    pub const fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }
}

impl std::fmt::Debug for IssuedCode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IssuedCode")
            .field("issue_id", &self.issue_id)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// A live link [`VerificationTokenStore::find_link`] found, read without a lock: its
/// [`subject`](Self::subject) tells the product which account (or flow) to lock before
/// [`VerificationTokenStore::consume_link_in`]. It fences the issue it found: after a re-issue it
/// consumes nothing.
#[derive(Debug)]
pub struct FoundLink {
    purpose: VerificationPurpose,
    subject: VerificationSubject,
    issue_id: IssueId,
}

impl FoundLink {
    /// The link's purpose.
    #[must_use]
    pub const fn purpose(&self) -> &VerificationPurpose {
        &self.purpose
    }

    /// Whom the link is for.
    #[must_use]
    pub const fn subject(&self) -> &VerificationSubject {
        &self.subject
    }
}

/// A token consumed by its confirmation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerificationRecord {
    purpose: VerificationPurpose,
    subject: VerificationSubject,
    target: Option<VerificationTarget>,
    issue_id: IssueId,
    issued_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
}

impl VerificationRecord {
    /// The token's purpose.
    #[must_use]
    pub const fn purpose(&self) -> &VerificationPurpose {
        &self.purpose
    }

    /// Whom the token was for.
    #[must_use]
    pub const fn subject(&self) -> &VerificationSubject {
        &self.subject
    }

    /// What the token carried.
    #[must_use]
    pub const fn target(&self) -> Option<&VerificationTarget> {
        self.target.as_ref()
    }

    /// The consumed issue's fence, for the idempotency key of what the confirmation sends.
    #[must_use]
    pub const fn issue_id(&self) -> &IssueId {
        &self.issue_id
    }

    /// When the store issued it.
    #[must_use]
    pub const fn issued_at(&self) -> DateTime<Utc> {
        self.issued_at
    }

    /// When it would have expired.
    #[must_use]
    pub const fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }
}

/// A live token of one purpose and subject, without its secret, for a page saying "a code was
/// sent".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingVerification {
    kind: VerificationKind,
    target: Option<VerificationTarget>,
    issue_id: IssueId,
    issued_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
    attempts_left: u8,
}

impl PendingVerification {
    /// Link or code.
    #[must_use]
    pub const fn kind(&self) -> VerificationKind {
        self.kind
    }

    /// What the token carries.
    #[must_use]
    pub const fn target(&self) -> Option<&VerificationTarget> {
        self.target.as_ref()
    }

    /// The issue's fence.
    #[must_use]
    pub const fn issue_id(&self) -> &IssueId {
        &self.issue_id
    }

    /// When the store issued it.
    #[must_use]
    pub const fn issued_at(&self) -> DateTime<Utc> {
        self.issued_at
    }

    /// When it stops verifying.
    #[must_use]
    pub const fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }

    /// Attempts left (1 for a link).
    #[must_use]
    pub const fn attempts_left(&self) -> u8 {
        self.attempts_left
    }
}

/// The answer to a code.
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use]
pub enum CodeVerdict {
    /// The code was right and is now spent.
    Accepted(VerificationRecord),
    /// Malformed, wrong, expired, used, superseded, exhausted, or for another purpose or
    /// subject: one answer for all. A wrong or malformed code spent one attempt of a live code,
    /// which holds only if the caller **commits** after this answer; a rollback restores it.
    Rejected,
}

impl CodeVerdict {
    /// A stable `snake_case` name for logs and metrics labels.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Accepted(_) => "accepted",
            Self::Rejected => "rejected",
        }
    }
}

/// Logs a consume decision at DEBUG: the purpose, the token kind and the verdict, never the
/// subject or the secret.
fn log_consumed(purpose: &VerificationPurpose, token_kind: &'static str, verdict: &'static str) {
    aster_forge_logging::debug!(
        purpose = purpose.as_str(),
        token_kind,
        verdict,
        "verification token checked"
    );
}

/// The `aster_forge_auth_verification_tokens` table (features `verification` and `store`): one-time
/// links and codes, one per purpose and subject.
///
/// - **Secrets are never stored.** A link's secret (256 bits) is stored as its SHA-256; a code
///   as HMAC-SHA-256 under the [`CodeHashKey`], bound to the purpose and subject.
/// - **Issuing supersedes.** Issuing for a purpose and subject replaces the token there, and the
///   old link or code stops verifying at once. Each issue has a new [`IssueId`] fence.
/// - **Single use.** A link is consumed once; a code once, within its attempts. A wrong or
///   malformed code spends an attempt.
/// - **One answer.** An unknown, expired, used, superseded, exhausted or fenced token, and a
///   token of another purpose or subject, is `None` or [`CodeVerdict::Rejected`] alike.
///
/// Every write takes an [`AuthTxn`] at the `Token` stage of the lock order (account → flow →
/// mfa → cooldown → **token** → identity) inside the product's
/// [`with_auth_transaction`](crate::with_auth_transaction) call; anonymous flows (a `flow:`
/// subject) use it without an account. Each write locks its row first and reads the clock after
/// the lock, so a write that waited records the time it ran at: the store holds the product's
/// clock as an [`aster_forge_db::clock::Clock`], which reads only with a lock witness
/// (#286). Times have microsecond precision (the shared [`aster_forge_utils::time`] check), as in
/// the other Forge tables.
///
/// It is a `ForgeStore` of the auth domain: built only from a `ForgeReady` whose verified set
/// contains its table (`verification::migrations()` extended). The table holds at most one row
/// per purpose and subject; [`Self::delete_expired`] removes expired rows. Every `*_in` call must
/// get an [`AuthTxn`] from a transaction on that same database (any connection or pool to it):
/// the writes go to the transaction's database while [`Self::find_link`], [`Self::find_pending`]
/// and [`Self::delete_expired`] use the verified one, so a transaction on another database, even
/// one migrated the same way, writes where those never look, and nothing reports it.
///
/// Every write returns its error for the callback to return, so the transaction rolls back.
/// Cancelling the whole `with_auth_transaction` call rolls back too, but cancelling only a
/// method's future inside the callback (a `timeout` around it, say) does not end the transaction:
/// an issue cancelled after its lock may leave its dead placeholder row, and a code check may have
/// spent its attempt. Return such a timeout from the callback as an error, never swallow it and
/// return `Ok`.
#[derive(Clone)]
pub struct VerificationTokenStore {
    db: DatabaseConnection,
    clock: Clock,
    code_key: CodeHashKey,
}

impl std::fmt::Debug for VerificationTokenStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VerificationTokenStore")
            .finish_non_exhaustive()
    }
}

impl ForgeStore for VerificationTokenStore {
    const DOMAIN: ReverseDns = DOMAIN;
    type Config = CodeHashKey;

    fn tables() -> Vec<TableSpec> {
        vec![TableSpec::of::<token::Entity>()]
    }

    fn assemble(proof: Verified<Self>, code_key: CodeHashKey) -> Self {
        let (db, clock) = proof.into_parts();
        Self {
            db,
            clock,
            code_key,
        }
    }
}

fn database(error: sea_orm::DbErr) -> VerificationStoreError {
    VerificationStoreError::Database(DbError::from(error))
}

/// An account subject needs the transaction to hold that account.
fn check_holder<H: Holder>(
    txn: &AuthTxn<'_, Token, H>,
    subject: &VerificationSubject,
) -> Result<()> {
    match subject.account() {
        Some(account) if txn.held_account() != Some(account) => {
            Err(VerificationStoreError::AccountNotHeld)
        }
        _ => Ok(()),
    }
}

/// The row's primary key.
fn key(subject: &VerificationSubject, purpose: &VerificationPurpose) -> Condition {
    Condition::all()
        .add(token::Column::Subject.eq(subject.as_str()))
        .add(token::Column::Purpose.eq(purpose.as_str()))
}

/// Whether the row's token still verifies at `now`.
fn live(row: &token::Model, now: DateTime<Utc>) -> bool {
    row.consumed_at.is_none() && now < row.expires_at && row.attempts_left > 0
}

/// Ensure-and-lock: inserts a dead placeholder row when there is none, or else changes nothing,
/// either way holding the row's exclusive lock (`PostgreSQL`, `MySQL`; on `SQLite` the
/// transaction holds the writer lock from `BEGIN IMMEDIATE`), and returns the row as read under
/// it. No shared lock is ever upgraded, so concurrent issuers queue instead of deadlocking.
async fn ensure_locked<'t>(
    db: &'t impl InTransaction,
    purpose: &VerificationPurpose,
    subject: &VerificationSubject,
) -> Result<Locked<'t, token::Model>> {
    let placeholder = token::ActiveModel {
        subject: Set(subject.as_str().to_owned()),
        purpose: Set(purpose.as_str().to_owned()),
        kind: Set(LINK.to_owned()),
        token_hash: Set(random_hash()),
        target: Set(None),
        binding: Set(None),
        attempts_left: Set(0),
        issue_id: Set(IssueId::generate().as_str().to_owned()),
        issued_at: Set(DateTime::UNIX_EPOCH),
        expires_at: Set(DateTime::UNIX_EPOCH),
        consumed_at: Set(None),
    };
    let ensured = lock::ensure_locked(
        db,
        placeholder,
        [token::Column::Subject, token::Column::Purpose],
    )
    .await
    .map_err(database)?;
    aster_forge_db::pause_point!("verification_tokens.locked");
    Ok(ensured)
}

/// Locks the row of `purpose` and `subject` and reads it, if there is one (`FOR UPDATE` on
/// `PostgreSQL` and `MySQL`; on `SQLite` the transaction already holds the writer lock from
/// `BEGIN IMMEDIATE`, so its read is current and no other writer runs meanwhile).
async fn lock_existing<'t>(
    db: &'t impl InTransaction,
    purpose: &VerificationPurpose,
    subject: &VerificationSubject,
) -> Result<LockedOne<'t, token::Model>> {
    let row = token::Entity::find()
        .filter(key(subject, purpose))
        .one_for_update(db)
        .await
        .map_err(database)?;
    aster_forge_db::pause_point!("verification_tokens.locked");
    Ok(row)
}

/// `Clock` for a reading the store cannot use.
fn clock_error(_: TimestampProblem) -> VerificationStoreError {
    VerificationStoreError::Clock
}

impl VerificationTokenStore {
    /// Issues a link for `purpose` and `subject`, superseding any token there. It expires at
    /// `min(now + lifetime, lifetime's not_after)` (microseconds, [`Lifetime::not_after`]
    /// truncated to them), with `now` read from the store's clock after the row lock.
    ///
    /// Mail the secret only after `with_auth_transaction` returned `Ok` (committed), keyed by
    /// the [`IssueId`].
    ///
    /// # Errors
    ///
    /// [`VerificationStoreError::AccountNotHeld`] for an account subject the transaction does
    /// not hold; [`VerificationStoreError::InvalidEntry`] when the lifetime's cap is not after `now`
    /// (field [`VerificationField::NotAfter`]); [`VerificationStoreError::Clock`] and
    /// [`VerificationStoreError::Database`]. Return the error from the callback so the
    /// transaction rolls back; a timeout around this call too (see the type's docs), or the
    /// commit could keep a dead placeholder row. [`Self::issue_code_in`] writes the same way.
    pub async fn issue_link_in<H: Holder>(
        &self,
        txn: &AuthTxn<'_, Token, H>,
        purpose: &VerificationPurpose,
        subject: &VerificationSubject,
        target: Option<&VerificationTarget>,
        lifetime: Lifetime,
    ) -> Result<IssuedLink> {
        let issue = Issue {
            purpose,
            subject,
            kind: LINK,
            target,
            attempts: 1,
            lifetime,
        };
        // 256 random bits never repeat the superseded link.
        let (secret, issue_id, expires_at) = self
            .issue(txn, issue, |_| {
                let secret = LinkSecret::generate();
                (secret.hash(), secret)
            })
            .await?;
        Ok(IssuedLink {
            secret,
            issue_id,
            expires_at,
        })
    }

    /// Issues a code of `policy` for `purpose` and `subject`, superseding any token there; it
    /// expires as [`Self::issue_link_in`] describes, with `policy`'s lifetime.
    ///
    /// # Errors
    ///
    /// As [`Self::issue_link_in`].
    pub async fn issue_code_in<H: Holder>(
        &self,
        txn: &AuthTxn<'_, Token, H>,
        purpose: &VerificationPurpose,
        subject: &VerificationSubject,
        target: Option<&VerificationTarget>,
        policy: CodePolicy,
    ) -> Result<IssuedCode> {
        let issue = Issue {
            purpose,
            subject,
            kind: CODE,
            target,
            attempts: attempts(policy),
            lifetime: policy.ttl(),
        };
        // Short codes can repeat: a new code equal to the superseded one would let the old
        // message's code verify for the new issue, so it is drawn again.
        let (code, issue_id, expires_at) = self
            .issue(txn, issue, |previous| {
                fresh_code(
                    previous,
                    |code| self.code_key.hash(purpose, subject, code),
                    || generate_code(policy),
                )
            })
            .await?;
        Ok(IssuedCode {
            code,
            issue_id,
            expires_at,
        })
    }

    /// Locks the row (ensure-and-lock), draws the secret with `secret` (given the superseded
    /// token's hash for a code, read under the lock), reads the clock and writes the issue.
    async fn issue<H: Holder, T>(
        &self,
        txn: &AuthTxn<'_, Token, H>,
        issue: Issue<'_>,
        secret: impl FnOnce(Option<&str>) -> (String, T),
    ) -> Result<(T, IssueId, DateTime<Utc>)> {
        check_holder(txn, issue.subject)?;
        let db = &txn.transaction();
        let ensured = ensure_locked(db, issue.purpose, issue.subject).await?;
        // Read under the ensure's lock: the superseded token, or the placeholder just inserted.
        let previous = (issue.kind == CODE).then(|| ensured.token_hash.clone());
        let (token_hash, secret) = secret(previous.as_deref());
        let now = self.clock.now(&ensured).map_err(clock_error)?;
        let expires_at = expiry(now, issue.lifetime)?;
        let issue_id = IssueId::generate();
        let target = issue.target.map(|target| target.value().to_owned());
        let binding = issue
            .target
            .and_then(VerificationTarget::binding)
            .map(str::to_owned);
        token::Entity::update_many()
            .col_expr(token::Column::Kind, Expr::value(issue.kind))
            .col_expr(token::Column::TokenHash, Expr::value(token_hash))
            .col_expr(token::Column::Target, Expr::value(target))
            .col_expr(token::Column::Binding, Expr::value(binding))
            .col_expr(token::Column::AttemptsLeft, Expr::value(issue.attempts))
            .col_expr(token::Column::IssueId, Expr::value(issue_id.as_str()))
            .col_expr(token::Column::IssuedAt, Expr::value(now))
            .col_expr(token::Column::ExpiresAt, Expr::value(expires_at))
            .col_expr(
                token::Column::ConsumedAt,
                Expr::value(Option::<DateTime<Utc>>::None),
            )
            .filter(key(issue.subject, issue.purpose))
            .exec(db)
            .await
            .map_err(database)?;
        aster_forge_logging::debug!(
            purpose = issue.purpose.as_str(),
            token_kind = issue.kind,
            "verification token issued"
        );
        Ok((secret, issue_id, expires_at))
    }

    /// The live link of `purpose` whose secret is `secret`, read without a lock and outside any
    /// transaction, so the product learns whom it is for (its subject) and can lock that account
    /// first. `None` for an unknown, expired, used or superseded link, or one of another purpose.
    ///
    /// # Errors
    ///
    /// [`VerificationStoreError::Clock`] and [`VerificationStoreError::Database`].
    pub async fn find_link(
        &self,
        purpose: &VerificationPurpose,
        secret: &LinkSecret,
    ) -> Result<Option<FoundLink>> {
        let row = token::Entity::find()
            .filter(token::Column::TokenHash.eq(secret.hash()))
            .filter(token::Column::Purpose.eq(purpose.as_str()))
            .filter(token::Column::Kind.eq(LINK))
            .one(&self.db)
            .await
            .map_err(database)?;
        let now = self
            .clock
            .now_unlocked(WaitBound::NoLock)
            .map_err(clock_error)?;
        Ok(row.filter(|row| live(row, now)).map(|row| FoundLink {
            purpose: purpose.clone(),
            subject: VerificationSubject::stored(row.subject),
            issue_id: IssueId::stored(row.issue_id),
        }))
    }

    /// Consumes the link `found`, if it is still the live issue it found: locks the row, reads
    /// the clock, and returns the record of the consumed token, or `None` when it was consumed,
    /// superseded (a re-issue since [`Self::find_link`]), revoked or expired meanwhile.
    ///
    /// # Errors
    ///
    /// [`VerificationStoreError::AccountNotHeld`] when the link is for an account the
    /// transaction does not hold; [`VerificationStoreError::Clock`] and
    /// [`VerificationStoreError::Database`].
    pub async fn consume_link_in<H: Holder>(
        &self,
        txn: &AuthTxn<'_, Token, H>,
        found: FoundLink,
    ) -> Result<Option<VerificationRecord>> {
        check_holder(txn, &found.subject)?;
        let db = &txn.transaction();
        let LockedOne::Found(row) = lock_existing(db, &found.purpose, &found.subject).await? else {
            log_consumed(&found.purpose, LINK, "rejected");
            return Ok(None);
        };
        let now = self.clock.now(&row).map_err(clock_error)?;
        let row = row.into_row();
        if !(row.kind == LINK && row.issue_id == found.issue_id.as_str() && live(&row, now)) {
            log_consumed(&found.purpose, LINK, "rejected");
            return Ok(None);
        }
        token::Entity::update_many()
            .col_expr(token::Column::ConsumedAt, Expr::value(Some(now)))
            .col_expr(token::Column::AttemptsLeft, Expr::value(0_i16))
            .filter(key(&found.subject, &found.purpose))
            .exec(db)
            .await
            .map_err(database)?;
        log_consumed(&found.purpose, LINK, "accepted");
        Ok(Some(record(found.purpose, row)))
    }

    /// Checks `input` against the live code of `purpose` and `subject`: on a match the code is
    /// spent and [`CodeVerdict::Accepted`] carries its record. Anything else is
    /// [`CodeVerdict::Rejected`]; a wrong code, or a malformed one (anything but 6 to 10 ASCII
    /// digits, hashed as a fixed dummy so it costs the same), spends one attempt of a live code.
    ///
    /// **Commit after `Rejected`**: the spent attempt is a write of this transaction, so the
    /// attempt budget holds only if the callback returns `Ok` and the transaction commits.
    ///
    /// # Errors
    ///
    /// [`VerificationStoreError::AccountNotHeld`] for an account subject the transaction does
    /// not hold; [`VerificationStoreError::Clock`] and [`VerificationStoreError::Database`].
    pub async fn consume_code_in<H: Holder>(
        &self,
        txn: &AuthTxn<'_, Token, H>,
        purpose: &VerificationPurpose,
        subject: &VerificationSubject,
        input: &str,
    ) -> Result<CodeVerdict> {
        check_holder(txn, subject)?;
        let code = code_input(input);
        let hash = self
            .code_key
            .hash(purpose, subject, code.unwrap_or(MALFORMED_CODE));
        let db = &txn.transaction();
        let LockedOne::Found(row) = lock_existing(db, purpose, subject).await? else {
            log_consumed(purpose, CODE, CodeVerdict::Rejected.as_str());
            return Ok(CodeVerdict::Rejected);
        };
        let now = self.clock.now(&row).map_err(clock_error)?;
        let row = row.into_row();
        if !(row.kind == CODE && live(&row, now)) {
            log_consumed(purpose, CODE, CodeVerdict::Rejected.as_str());
            return Ok(CodeVerdict::Rejected);
        }
        let matched = code.is_some()
            && aster_forge_crypto::constant_time_eq(hash.as_bytes(), row.token_hash.as_bytes());
        let mut update = token::Entity::update_many().col_expr(
            token::Column::AttemptsLeft,
            Expr::value(row.attempts_left.saturating_sub(1)),
        );
        if matched {
            update = update.col_expr(token::Column::ConsumedAt, Expr::value(Some(now)));
        }
        update
            .filter(key(subject, purpose))
            .exec(db)
            .await
            .map_err(database)?;
        let verdict = if matched {
            CodeVerdict::Accepted(record(purpose.clone(), row))
        } else {
            CodeVerdict::Rejected
        };
        log_consumed(purpose, CODE, verdict.as_str());
        Ok(verdict)
    }

    /// The live token of `purpose` and `subject`, without its secret, read outside any
    /// transaction; `None` when there is none, or it expired, was used or exhausted.
    ///
    /// # Errors
    ///
    /// [`VerificationStoreError::Clock`] and [`VerificationStoreError::Database`].
    pub async fn find_pending(
        &self,
        purpose: &VerificationPurpose,
        subject: &VerificationSubject,
    ) -> Result<Option<PendingVerification>> {
        let row = token::Entity::find()
            .filter(key(subject, purpose))
            .one(&self.db)
            .await
            .map_err(database)?;
        let now = self
            .clock
            .now_unlocked(WaitBound::NoLock)
            .map_err(clock_error)?;
        Ok(row
            .filter(|row| live(row, now))
            .map(|row| PendingVerification {
                kind: if row.kind == CODE {
                    VerificationKind::Code
                } else {
                    VerificationKind::Link
                },
                target: VerificationTarget::stored(row.target, row.binding),
                issue_id: IssueId::stored(row.issue_id),
                issued_at: row.issued_at,
                expires_at: row.expires_at,
                attempts_left: u8::try_from(row.attempts_left).unwrap_or(0),
            }))
    }

    /// Revokes the token of `purpose` and `subject` (a cancelled email change, say): its row is
    /// removed. Returns whether a live token was revoked.
    ///
    /// # Errors
    ///
    /// [`VerificationStoreError::AccountNotHeld`] for an account subject the transaction does
    /// not hold; [`VerificationStoreError::Clock`] and [`VerificationStoreError::Database`].
    pub async fn revoke_in<H: Holder>(
        &self,
        txn: &AuthTxn<'_, Token, H>,
        purpose: &VerificationPurpose,
        subject: &VerificationSubject,
    ) -> Result<bool> {
        check_holder(txn, subject)?;
        let db = &txn.transaction();
        let LockedOne::Found(row) = lock_existing(db, purpose, subject).await? else {
            return Ok(false);
        };
        let now = self.clock.now(&row).map_err(clock_error)?;
        let row = row.into_row();
        token::Entity::delete_many()
            .filter(key(subject, purpose))
            .exec(db)
            .await
            .map_err(database)?;
        Ok(live(&row, now))
    }

    /// Removes every token of `subject`, of every purpose, live or not: what a foreign key's
    /// cascade did when the product deletes the account (there is no foreign key across
    /// domains). Returns the number of rows removed.
    ///
    /// # Errors
    ///
    /// [`VerificationStoreError::AccountNotHeld`] for an account subject the transaction does
    /// not hold; [`VerificationStoreError::Database`].
    pub async fn revoke_subject_in<H: Holder>(
        &self,
        txn: &AuthTxn<'_, Token, H>,
        subject: &VerificationSubject,
    ) -> Result<u64> {
        check_holder(txn, subject)?;
        let removed = token::Entity::delete_many()
            .filter(token::Column::Subject.eq(subject.as_str()))
            .exec(&txn.transaction())
            .await
            .map_err(database)?;
        Ok(removed.rows_affected)
    }

    /// Deletes up to `limit` tokens that expired by now, oldest first, in batches of at most 256
    /// rows each committed on its own, and returns how many it deleted. A token re-issued between
    /// the select and the delete is not deleted: the delete matches each row's selected issue id,
    /// so a re-issue counts even when the re-issuing instance's clock lags this one's by more
    /// than the lifetime. The table holds at most one row per purpose and subject, and
    /// expired rows stay until this removes them; run it periodically.
    ///
    /// # Errors
    ///
    /// [`VerificationStoreError::Clock`] and [`VerificationStoreError::Database`]; batches
    /// deleted before an error stay deleted.
    pub async fn delete_expired(&self, limit: NonZeroU32) -> Result<u64> {
        let now = self
            .clock
            .now_unlocked(WaitBound::RowLocksOf(
                "a token step that locked a token before it expired",
            ))
            .map_err(clock_error)?;
        let deleted = delete_fenced::<token::Entity, (String, String, String)>(
            &self.db,
            limit,
            || {
                token::Entity::find()
                    .select_only()
                    .column(token::Column::Subject)
                    .column(token::Column::Purpose)
                    .column(token::Column::IssueId)
                    .filter(token::Column::ExpiresAt.lte(now))
                    .order_by_asc(token::Column::ExpiresAt)
            },
            // Every issue has a new id, so the selected one is gone after a re-issue (whatever the
            // re-issuing clock read).
            |(subject, purpose, issue_id)| {
                Condition::all()
                    .add(token::Column::Subject.eq(subject.as_str()))
                    .add(token::Column::Purpose.eq(purpose.as_str()))
                    .add(token::Column::IssueId.eq(issue_id.as_str()))
            },
        )
        .await
        .map_err(database)?;
        aster_forge_logging::debug!(
            table = "aster_forge_auth_verification_tokens",
            deleted,
            limit = limit.get(),
            "expired verification rows deleted"
        );
        Ok(deleted)
    }
}

/// One issue's inputs.
struct Issue<'a> {
    purpose: &'a VerificationPurpose,
    subject: &'a VerificationSubject,
    kind: &'static str,
    target: Option<&'a VerificationTarget>,
    attempts: i16,
    lifetime: Lifetime,
}

/// `min(now + secs, not_after)` as stored: the shared [`storable`] check truncates to
/// microseconds. `now` is a stored reading, so `now + secs` (at most 30 days later) never
/// overflows chrono.
/// The attempts column of `policy`'s code.
#[expect(
    clippy::cast_possible_truncation,
    reason = "CodeAttempts is at most 20: it fits i16"
)]
const fn attempts(policy: CodePolicy) -> i16 {
    policy.max_attempts().get() as i16
}

pub(super) fn expiry(now: DateTime<Utc>, lifetime: Lifetime) -> Result<DateTime<Utc>> {
    let by_ttl = now + TimeDelta::seconds(i64::from(lifetime.ttl().as_secs()));
    let expires_at = lifetime.cap().map_or(by_ttl, |cap| by_ttl.min(cap));
    // A cap inside a leap second is the caller's time, which the store cannot place: refused
    // like any unstorable time it is handed. A cap before the year 1000 is in the past.
    let expires_at = match storable(expires_at) {
        Ok(at) => at,
        Err(TimestampProblem::LeapSecond) => {
            return Err(invalid(
                VerificationField::NotAfter,
                VerificationFieldProblem::Timestamp(TimestampProblem::LeapSecond),
            ));
        }
        Err(TimestampProblem::BeforeYear1000) => {
            return Err(invalid(
                VerificationField::NotAfter,
                VerificationFieldProblem::NotInTheFuture,
            ));
        }
        // After the cap: a capped expiry every backend stores is fine even when `now + ttl` is
        // not.
        Err(_) => return Err(VerificationStoreError::Clock),
    };
    if expires_at <= now {
        return Err(invalid(
            VerificationField::NotAfter,
            VerificationFieldProblem::NotInTheFuture,
        ));
    }
    Ok(expires_at)
}

fn record(purpose: VerificationPurpose, row: token::Model) -> VerificationRecord {
    VerificationRecord {
        purpose,
        subject: VerificationSubject::stored(row.subject),
        target: VerificationTarget::stored(row.target, row.binding),
        issue_id: IssueId::stored(row.issue_id),
        issued_at: row.issued_at,
        expires_at: row.expires_at,
    }
}
