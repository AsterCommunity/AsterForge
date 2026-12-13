//! The verification token table and its store: the store and the steps every token shares
//! (locking a row, writing an issue, its expiry) here; links in `link`, codes in `code`,
//! reads and removals in `upkeep`, what they return in `outcome`.

use aster_forge_db::DbError;
use aster_forge_db::clock::Clock;
use aster_forge_db::lock::{self, Locked, LockedOne, LockingSelect as _};
use aster_forge_db::schema::{ForgeStore, TableSpec, Verified};
use aster_forge_db::transaction::InTransaction;
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::time::{TimestampProblem, storable};
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait as _, Condition, DatabaseConnection, DeleteMany, EntityTrait as _,
    QueryFilter as _, UpdateMany,
};

use super::error::{
    Result, VerificationField, VerificationFieldProblem, VerificationStoreError, invalid,
};
use super::policy::Lifetime;
#[cfg(feature = "mfa")]
use super::secret::CodeHashKey;
use super::secret::{IssueId, LinkKey, TokenKeys, random_hash};
use super::subject::{VerificationPurpose, VerificationSubject, VerificationTarget};
use crate::AuthTxn;
use crate::stage::Holder;

#[cfg(feature = "mfa")]
mod code;
pub(crate) mod entity;
mod expiry;
#[cfg(test)]
pub(crate) mod fixtures;
mod link;
mod outcome;
#[cfg(all(test, feature = "migrations"))]
mod tests;
mod upkeep;

#[cfg(feature = "mfa")]
pub(crate) use outcome::{CodeVerdict, IssuedCode};
pub(crate) use outcome::{FoundLink, IssuedLink, LinkPlan, Mailing, VerificationRecord};

use entity as token;

/// The auth domain: the name of its migration set, the prefix of its migration entries
/// (`com.astercosm.forge.auth/<entry>`) and the verification stores' `ForgeStore::DOMAIN`.
/// The MFA tables are their own domain within it (`com.astercosm.forge.auth.mfa`).
pub const VERIFICATION_DOMAIN: ReverseDns = ReverseDns::new("com.astercosm.forge.auth");

const LINK: &str = "link";
#[cfg(feature = "mfa")]
const CODE: &str = "code";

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

/// The `aster_forge_auth_verification_tokens` table (feature `accounts`): one-time
/// links and codes, one per purpose and subject.
///
/// - **Secrets are never stored.** A link's secret is derived under the link key ([`TokenKeys`]) from the
///   purpose, the subject and the issue's random [`IssueId`] ([`LinkSecret`](crate::verification::LinkSecret)) and stored as its
///   SHA-256; a code as HMAC-SHA-256 under the code key, bound to the purpose and subject.
/// - **A live link is mailed again.** [`Self::mail_link_in`] gives the same link while more than
///   half its lifetime is left and its target is unchanged, so a request for mail never ends the
///   link already in the mailbox; otherwise it issues a new one.
/// - **Issuing supersedes.** A new issue for a purpose and subject replaces the token there, and
///   the old link or code stops verifying at once. Each issue has a new [`IssueId`] fence.
/// - **Single use.** A link is consumed once; a code once, within its attempts. A wrong or
///   malformed code spends an attempt.
/// - **One answer.** An unknown, expired, used, superseded, exhausted or fenced token, and a
///   token of another purpose or subject, is `None` or [`CodeVerdict::Rejected`] alike.
///
/// Every write takes an [`AuthTxn`] at the `Token` stage of the lock order (account → flow →
/// mfa → cooldown → **token** → identity) inside the product's
/// transaction of an [`AuthConnection`](crate::AuthConnection); anonymous flows (a `flow:`
/// subject) use it without an account. Each write locks its row first and reads the clock after
/// the lock, so a write that waited records the time it ran at: the store holds the product's
/// clock as an [`aster_forge_db::clock::Clock`], which reads only with a lock witness
/// (#286). Times have microsecond precision (the shared [`aster_forge_utils::time`] check), as in
/// the other Forge tables.
///
/// It is a `ForgeStore` of the auth domain: built only from a `ForgeReady` whose verified set
/// contains its table (`verification::migrations()` extended). The table holds at most one row
/// per purpose and subject; `delete_expired` removes expired rows. Every `*_in` call must
/// get an [`AuthTxn`] from a transaction on that same database (any connection or pool to it):
/// the writes go to the transaction's database while [`Self::find_link`] and `delete_expired`
/// use the verified one, so a transaction on another database, even
/// one migrated the same way, writes where those never look, and nothing reports it.
///
/// Every write returns its error for the callback to return, so the transaction rolls back.
/// Cancelling the whole transaction call rolls back too, but cancelling only a
/// method's future inside the callback (a `timeout` around it, say) does not end the transaction:
/// an issue cancelled after its lock may leave its dead placeholder row, and a code check may have
/// spent its attempt. Return such a timeout from the callback as an error, never swallow it and
/// return `Ok`.
#[derive(Clone)]
pub(crate) struct VerificationTokenStore {
    db: DatabaseConnection,
    clock: Clock,
    #[cfg(feature = "mfa")]
    code_key: CodeHashKey,
    link_key: LinkKey,
}

impl std::fmt::Debug for VerificationTokenStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VerificationTokenStore")
            .finish_non_exhaustive()
    }
}

impl ForgeStore for VerificationTokenStore {
    const DOMAIN: ReverseDns = VERIFICATION_DOMAIN;
    type Config = TokenKeys;

    fn tables() -> Vec<TableSpec> {
        vec![TableSpec::of::<token::Entity>()]
    }

    fn assemble(proof: Verified<Self>, keys: TokenKeys) -> Self {
        let (db, clock) = proof.into_parts();
        Self {
            db,
            clock,
            #[cfg(feature = "mfa")]
            code_key: keys.code,
            link_key: keys.link,
        }
    }
}

fn database(error: sea_orm::DbErr) -> VerificationStoreError {
    VerificationStoreError::Database(DbError::from(error))
}

/// An account subject needs the transaction to hold that account.
fn check_holder<S, H: Holder>(
    txn: &AuthTxn<'_, S, H>,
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

/// The `UPDATE` of the token row of `subject` and `purpose`, by its full primary key, to which a
/// caller adds its columns. #543's one-row exemption: every caller runs it in its auth transaction
/// on the row `ensure_locked` or `lock_existing` locked, so it locks no other row.
fn update_locked(
    subject: &VerificationSubject,
    purpose: &VerificationPurpose,
) -> UpdateMany<token::Entity> {
    #[expect(
        clippy::disallowed_methods,
        reason = "#543 one-row exemption: one token row by its full primary key, under the row lock `ensure_locked` or `lock_existing` took"
    )]
    let update = token::Entity::update_many();
    update.filter(key(subject, purpose))
}

/// The `DELETE` of the token row of `subject` and `purpose`, by its full primary key. #543's
/// one-row exemption, as [`update_locked`]: the caller holds the row's lock.
fn delete_locked(
    subject: &VerificationSubject,
    purpose: &VerificationPurpose,
) -> DeleteMany<token::Entity> {
    #[expect(
        clippy::disallowed_methods,
        reason = "#543 one-row exemption: one token row by its full primary key, under the row lock `lock_existing` took"
    )]
    let delete = token::Entity::delete_many();
    delete.filter(key(subject, purpose))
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
    let placeholder = token::Model {
        subject: subject.as_str().to_owned(),
        purpose: purpose.as_str().to_owned(),
        kind: LINK.to_owned(),
        token_hash: random_hash(),
        target: None,
        binding: None,
        attempts_left: 0,
        issue_id: IssueId::generate().as_str().to_owned(),
        issued_at: DateTime::UNIX_EPOCH,
        expires_at: DateTime::UNIX_EPOCH,
        consumed_at: None,
    };
    let ensured = lock::ensure_locked(db, placeholder)
        .await
        .map_err(VerificationStoreError::Database)?;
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

/// Writes `issue` over the locked row at `now`, as `issue_id` with `token_hash`, and returns its
/// expiry.
async fn write_issue(
    db: &impl InTransaction,
    issue: Issue<'_>,
    now: DateTime<Utc>,
    token_hash: String,
    issue_id: &IssueId,
) -> Result<DateTime<Utc>> {
    let expires_at = expiry(now, issue.lifetime)?;
    let target = issue.target.map(|target| target.value().to_owned());
    let binding = issue
        .target
        .and_then(VerificationTarget::binding)
        .map(str::to_owned);
    update_locked(issue.subject, issue.purpose)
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
        .exec(db)
        .await
        .map_err(database)?;
    aster_forge_logging::debug!(
        purpose = issue.purpose.as_str(),
        token_kind = issue.kind,
        "verification token issued"
    );
    Ok(expires_at)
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

/// `min(now + ttl, not_after)` as stored: the shared [`storable`] check truncates to
/// microseconds. `now` is a stored reading, so `now + ttl` (at most 30 days later) stays far
/// inside chrono's range: the checked add is defensive and unreachable, and would answer
/// `Clock(AfterYear9999)`.
pub(super) fn expiry(now: DateTime<Utc>, lifetime: Lifetime) -> Result<DateTime<Utc>> {
    let by_ttl = now
        .checked_add_signed(TimeDelta::seconds(lifetime.ttl().get::<i64>()))
        .ok_or(VerificationStoreError::Clock(
            TimestampProblem::AfterYear9999,
        ))?;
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
        Err(problem) => return Err(VerificationStoreError::Clock(problem)),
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
