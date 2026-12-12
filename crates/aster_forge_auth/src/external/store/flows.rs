//! The login and pending flow tables and their store: crate-private, used only by the sign-in
//! kernel.

use std::num::NonZeroU32;

use crate::AuthTxn;
use crate::stage::Flow;
use aster_forge_db::clock::Clock;
use aster_forge_db::clock::WaitBound;
use aster_forge_db::lock::{Inserted, KeyOrdered, LockedOne, LockingSelect as _, insert_locked};
use aster_forge_db::schema::{ForgeStore, TableSpec, Verified};
use aster_forge_db::transaction::{InTransaction, with_transaction};
use aster_forge_db::{DatabaseErrorKind, DbError};
use aster_forge_utils::reverse_dns::ReverseDns;
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait as _, Condition, DatabaseConnection, EntityTrait, Iterable as _,
    PrimaryKeyToColumn, PrimaryKeyTrait, QueryFilter as _, Set, UpdateMany,
};
use sea_orm::{QueryOrder as _, QuerySelect as _};

use super::identifiers::{IdentityNamespace, IdentitySubject, ProviderId};
use super::identities::link::SNAPSHOT_MAX_BYTES;
use super::{
    DOMAIN, Empty, ExternalAuthField, ExternalAuthStoreError, Result, check_text, database,
    login_flow, pending_flow,
};

mod values;

pub(crate) use values::{BrowserBinding, FlowHash, FlowLifetime, StateHash};

/// The longest nonce, in bytes.
const NONCE_MAX_BYTES: usize = 512;
/// The longest PKCE verifier, in bytes (RFC 7636 allows 128 characters).
const PKCE_VERIFIER_MAX_BYTES: usize = 256;
/// The longest redirect URI or return path, in bytes.
const URI_MAX_BYTES: usize = 2048;
/// Rows [`ExternalAuthFlowStore::delete_expired`] deletes per batch.
const DELETE_BATCH: u32 = 256;

/// Logs one flow step at DEBUG (#294): the operation, the provider when the step knows it, and
/// the outcome. Never a state, a flow token, a binding, a nonce, a verifier or a URI.
fn log_flow(operation: &'static str, provider: Option<ProviderId>, outcome: &'static str) {
    aster_forge_logging::debug!(
        operation,
        provider_id = provider.map(ProviderId::get),
        outcome,
        "external auth flow step finished"
    );
}

/// The outcome of a step on a pending flow that may be closed.
fn log_pending(operation: &'static str, flow: Option<&PendingFlow>, found: &'static str) {
    log_flow(
        operation,
        flow.map(|flow| flow.provider),
        if flow.is_some() { found } else { "closed" },
    );
}

/// A sign-in to start: what the callback needs from the redirect.
#[derive(Clone, Copy, Debug)]
pub(crate) struct NewLoginFlow<'a> {
    pub(crate) state: &'a StateHash,
    pub(crate) binding: &'a BrowserBinding,
    pub(crate) provider: ProviderId,
    pub(crate) nonce: Option<&'a str>,
    pub(crate) pkce_verifier: Option<&'a str>,
    pub(crate) redirect_uri: &'a str,
    /// Already normalized by the kernel.
    pub(crate) return_path: &'a str,
}

/// A login flow its callback consumed. Only [`ExternalAuthFlowStore::consume_login_in`] makes
/// one: the fields are private to this module, so the rest of the crate reads them through the
/// accessors and cannot build the `origin` [`ExternalAuthFlowStore::insert_pending_in`] takes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LoginFlow {
    /// When it stopped waiting for its callback (the callback came before).
    expires_at: DateTime<Utc>,
    binding: BrowserBinding,
    provider: ProviderId,
    nonce: Option<String>,
    pkce_verifier: Option<String>,
    redirect_uri: String,
    return_path: String,
}

impl LoginFlow {
    pub(crate) const fn provider(&self) -> ProviderId {
        self.provider
    }

    /// When the login flow stopped waiting for its callback: a pending flow begins before it, or
    /// not at all (`finish_callback`), so the browser's cookie covers its whole life.
    pub(crate) const fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }

    /// The binding of the browser that started it.
    pub(crate) const fn binding(&self) -> &BrowserBinding {
        &self.binding
    }

    pub(crate) fn nonce(&self) -> Option<&str> {
        self.nonce.as_deref()
    }

    pub(crate) fn pkce_verifier(&self) -> Option<&str> {
        self.pkce_verifier.as_deref()
    }

    pub(crate) fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    pub(crate) fn return_path(&self) -> &str {
        &self.return_path
    }
}

/// The identity a callback reported, kept by a pending flow until it is linked.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PendingIdentity<'a> {
    pub(crate) namespace: &'a IdentityNamespace,
    pub(crate) subject: &'a IdentitySubject,
    /// The address the provider vouches for, as judged under its lock (verified, or
    /// authoritative): never one only its raw verified flag reported.
    pub(crate) provider_email: Option<&'a str>,
    pub(crate) display_name: Option<&'a str>,
    pub(crate) preferred_username: Option<&'a str>,
}

/// A live pending flow.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingFlow {
    pub(crate) flow: FlowHash,
    pub(crate) binding: BrowserBinding,
    pub(crate) provider: ProviderId,
    pub(crate) namespace: IdentityNamespace,
    pub(crate) subject: IdentitySubject,
    pub(crate) provider_email: Option<String>,
    pub(crate) display_name: Option<String>,
    pub(crate) preferred_username: Option<String>,
    pub(crate) return_path: String,
    pub(crate) created_at: DateTime<Utc>,
    pub(crate) expires_at: DateTime<Utc>,
}

/// The `aster_forge_external_auth_login_flows` and `aster_forge_external_auth_pending_flows`
/// tables.
///
/// - A **login flow** lives from the redirect to the provider until its callback consumes it,
///   at most its lifetime. It is keyed by the hash of `state` and bound to the browser that
///   started it: a callback from another browser consumes nothing.
/// - A **pending flow** keeps a callback's identity while the user verifies an email, enters a
///   password or completes a second factor. It is created from the consumed login flow, whose
///   provider, browser binding and return path it copies, and is consumed once.
///
/// Every write takes an [`AuthTxn`] at the `Flow` stage, with or without an account (sign-ins
/// are anonymous until linked), locks its row first and reads the clock after the lock: an
/// insert writes the row first (taking its key's lock, and waiting for any lock that blocks the
/// insert), then reads the clock and sets the row's times ([`Inserted::stamp`]). On `SQLite` the
/// lock is the writer lock its transaction took at `BEGIN IMMEDIATE`. Expired and consumed rows
/// stay until [`Self::delete_expired`] removes them.
#[derive(Clone)]
pub(crate) struct ExternalAuthFlowStore {
    db: DatabaseConnection,
    clock: Clock,
}

impl std::fmt::Debug for ExternalAuthFlowStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExternalAuthFlowStore")
            .finish_non_exhaustive()
    }
}

impl ForgeStore for ExternalAuthFlowStore {
    const DOMAIN: ReverseDns = DOMAIN;
    type Config = ();

    fn tables() -> Vec<TableSpec> {
        vec![
            TableSpec::of::<login_flow::Entity>(),
            TableSpec::of::<pending_flow::Entity>(),
        ]
    }

    fn assemble(proof: Verified<Self>, (): ()) -> Self {
        let (db, clock) = proof.into_parts();
        Self { db, clock }
    }
}

/// The times a new row holds until [`stamp`] sets them: the epoch, so a row whose transaction
/// commits without them is already expired.
const UNSTAMPED: DateTime<Utc> = DateTime::UNIX_EPOCH;

/// The clock-after-the-lock step of both inserts (D1): the row `inserted` stands for was just
/// written with [`UNSTAMPED`] times (the insert took its key's lock and waited for any lock in
/// its way), so only now is the clock read, and `created_at` set to the reading and `expires_at`
/// to `lifetime` after it. A failure is [`ExternalAuthStoreError::AfterInsert`]: the caller's
/// transaction rolls back with the row (committed anyway, the row is expired from the start).
async fn stamp<E: EntityTrait>(
    clock: &Clock,
    inserted: Inserted<'_, E>,
    [created_at, expires_at]: [E::Column; 2],
    lifetime: FlowLifetime,
) -> Result<[DateTime<Utc>; 2]> {
    aster_forge_db::pause_point!("external_auth_flows.inserted");
    inserted
        .stamp(
            clock,
            [
                (created_at, TimeDelta::zero()),
                (
                    expires_at,
                    TimeDelta::seconds(i64::from(lifetime.as_secs())),
                ),
            ],
        )
        .await
        .map_err(ExternalAuthStoreError::AfterInsert)
}

/// A flow key the insert found taken: 256-bit keys never repeat, so this is a database fault,
/// classified as the unique-key conflict it is. Nothing was written.
fn key_taken() -> ExternalAuthStoreError {
    ExternalAuthStoreError::Database(DbError::Inferred {
        kind: DatabaseErrorKind::UniqueConstraint,
        what: "an external sign-in flow key is taken",
    })
}

fn check_optional(field: ExternalAuthField, value: Option<&str>, max_bytes: usize) -> Result<()> {
    value.map_or(Ok(()), |value| {
        check_text(field, value, max_bytes, Empty::Refused)
    })
}

impl ExternalAuthFlowStore {
    /// Starts a login flow that expires `lifetime` after the insert, and returns that expiry.
    /// Only its callback gets the flow back ([`Self::consume_login_in`]), so a pending flow is
    /// always made from a consumed one.
    ///
    /// # Errors
    ///
    /// [`super::ExternalAuthStoreError::InvalidEntry`] for a value its column cannot hold and
    /// [`super::ExternalAuthStoreError::Database`] for a failed insert or a `state` whose hash is
    /// taken (a 256-bit `state` never repeats), and nothing is written then;
    /// [`super::ExternalAuthStoreError::AfterInsert`] after the row was written: the caller's
    /// transaction must roll back (its boundary does on `Err`), and a row committed
    /// anyway keeps its placeholder epoch times, so it is already expired.
    pub(crate) async fn insert_login_in<H>(
        &self,
        txn: &AuthTxn<'_, Flow, H>,
        flow: NewLoginFlow<'_>,
        lifetime: FlowLifetime,
    ) -> Result<DateTime<Utc>> {
        check_optional(ExternalAuthField::Nonce, flow.nonce, NONCE_MAX_BYTES)?;
        check_optional(
            ExternalAuthField::PkceVerifier,
            flow.pkce_verifier,
            PKCE_VERIFIER_MAX_BYTES,
        )?;
        check_text(
            ExternalAuthField::RedirectUri,
            flow.redirect_uri,
            URI_MAX_BYTES,
            Empty::Refused,
        )?;
        check_text(
            ExternalAuthField::ReturnPath,
            flow.return_path,
            URI_MAX_BYTES,
            Empty::Refused,
        )?;
        let db = &txn.transaction();
        let inserted = insert_locked(
            db,
            login_flow::ActiveModel {
                state_hash: Set(flow.state.as_str().to_owned()),
                browser_binding_hash: Set(flow.binding.as_str().to_owned()),
                provider_id: Set(flow.provider.get()),
                nonce: Set(flow.nonce.map(str::to_owned)),
                pkce_verifier: Set(flow.pkce_verifier.map(str::to_owned)),
                redirect_uri: Set(flow.redirect_uri.to_owned()),
                return_path: Set(flow.return_path.to_owned()),
                created_at: Set(UNSTAMPED),
                expires_at: Set(UNSTAMPED),
                consumed_at: Set(None),
            },
        )
        .await
        .map_err(database)?
        .ok_or_else(key_taken)?;
        let [_, expires_at] = stamp(
            &self.clock,
            inserted,
            [login_flow::Column::CreatedAt, login_flow::Column::ExpiresAt],
            lifetime,
        )
        .await?;
        log_flow("insert_login", Some(flow.provider), "started");
        Ok(expires_at)
    }

    /// Consumes the login flow of `state` for its callback: locks the row by its key and the
    /// browser binding, reads the clock, and consumes it if it is neither consumed nor expired
    /// (it expires at `expires_at` exactly). `None` for an unknown, consumed or expired flow and
    /// for another browser's; only a consumption writes. Of concurrent callbacks, exactly one gets
    /// the flow.
    ///
    /// # Errors
    ///
    /// [`super::ExternalAuthStoreError::Clock`] and [`super::ExternalAuthStoreError::Database`].
    pub(crate) async fn consume_login_in<H>(
        &self,
        txn: &AuthTxn<'_, Flow, H>,
        state: &StateHash,
        binding: &BrowserBinding,
    ) -> Result<Option<LoginFlow>> {
        let db = &txn.transaction();
        let key = Condition::all()
            .add(login_flow::Column::StateHash.eq(state.as_str()))
            .add(login_flow::Column::BrowserBindingHash.eq(binding.as_str()));
        let row = login_flow::Entity::find()
            .filter(key)
            .one_for_update(db)
            .await
            .map_err(database)?;
        aster_forge_db::pause_point!("external_auth_login_flows.consume.locked");
        let LockedOne::Found(row) = row else {
            log_flow("consume_login", None, "closed");
            return Ok(None);
        };
        let now = self
            .clock
            .now(&row)
            .map_err(|_| ExternalAuthStoreError::Clock)?;
        let row = row.into_row();
        if row.consumed_at.is_some() || row.expires_at <= now {
            log_flow(
                "consume_login",
                Some(ProviderId::new(row.provider_id)),
                "closed",
            );
            return Ok(None);
        }
        update_held::<login_flow::Entity>(
            db,
            &row.state_hash,
            login_flow::Column::ConsumedAt,
            |update| update.col_expr(login_flow::Column::ConsumedAt, Expr::value(Some(now))),
        )
        .await?;
        log_flow(
            "consume_login",
            Some(ProviderId::new(row.provider_id)),
            "consumed",
        );
        Ok(Some(LoginFlow {
            expires_at: row.expires_at,
            binding: BrowserBinding::stored(row.browser_binding_hash),
            provider: ProviderId::new(row.provider_id),
            nonce: row.nonce,
            pkce_verifier: row.pkce_verifier,
            redirect_uri: row.redirect_uri,
            return_path: row.return_path,
        }))
    }

    /// Creates the pending flow `flow` for the identity a callback reported, from the login flow
    /// `origin` that callback consumed: it copies the provider, the browser binding and the
    /// return path, so the flow continues only in the browser that started the sign-in. It
    /// expires `lifetime` after the insert. At any stage, as the transaction's last write: the
    /// row's key is a fresh 256-bit hash, but on `MySQL` the insert lands in ranges others lock
    /// (the epoch placeholder `expires_at` inside the expiry sweep's next-key locks, a gap of the
    /// primary key that a lookup of an unknown hash locks). Those lockers never wait on the
    /// provider, a username claim or an account, so writing it last, after the provider's lock,
    /// forms no cycle; at worst it waits behind one sweep batch.
    ///
    /// # Errors
    ///
    /// [`super::ExternalAuthStoreError::InvalidEntry`] for a value its column cannot hold and
    /// [`super::ExternalAuthStoreError::Database`] for a failed insert or a taken flow hash (a
    /// 256-bit flow token never repeats), and nothing is written then;
    /// [`super::ExternalAuthStoreError::AfterInsert`] after the row was written: the caller's
    /// transaction must roll back (its boundary does on `Err`), and a row committed
    /// anyway keeps its placeholder epoch times, so it is already expired.
    pub(crate) async fn insert_pending_in<S, H>(
        &self,
        txn: &AuthTxn<'_, S, H>,
        origin: &LoginFlow,
        flow: &FlowHash,
        identity: PendingIdentity<'_>,
        lifetime: FlowLifetime,
    ) -> Result<PendingFlow> {
        check_optional(
            ExternalAuthField::Email,
            identity.provider_email,
            SNAPSHOT_MAX_BYTES,
        )?;
        check_optional(
            ExternalAuthField::DisplayName,
            identity.display_name,
            SNAPSHOT_MAX_BYTES,
        )?;
        check_optional(
            ExternalAuthField::PreferredUsername,
            identity.preferred_username,
            SNAPSHOT_MAX_BYTES,
        )?;
        let mut row = pending_flow::Model {
            flow_hash: flow.as_str().to_owned(),
            browser_binding_hash: origin.binding.as_str().to_owned(),
            provider_id: origin.provider.get(),
            identity_namespace: identity.namespace.as_str().to_owned(),
            subject: identity.subject.as_str().to_owned(),
            provider_email: identity.provider_email.map(str::to_owned),
            display_name: identity.display_name.map(str::to_owned),
            preferred_username: identity.preferred_username.map(str::to_owned),
            return_path: origin.return_path.clone(),
            created_at: UNSTAMPED,
            expires_at: UNSTAMPED,
            consumed_at: None,
        };
        let db = &txn.transaction();
        let inserted = insert_locked(db, pending_flow::ActiveModel::from(row.clone()))
            .await
            .map_err(database)?
            .ok_or_else(key_taken)?;
        [row.created_at, row.expires_at] = stamp(
            &self.clock,
            inserted,
            [
                pending_flow::Column::CreatedAt,
                pending_flow::Column::ExpiresAt,
            ],
            lifetime,
        )
        .await?;
        log_flow("insert_pending", Some(origin.provider), "started");
        Ok(pending(row))
    }

    /// Locks the live pending flow `flow` of the browser `binding` and reads it, for a step that
    /// re-checks it before writing elsewhere. `None` for an unknown, consumed or expired flow and
    /// for another browser's. Writes nothing.
    ///
    /// # Errors
    ///
    /// [`super::ExternalAuthStoreError::Clock`] and [`super::ExternalAuthStoreError::Database`].
    pub(crate) async fn lock_pending_in<H>(
        &self,
        txn: &AuthTxn<'_, Flow, H>,
        flow: &FlowHash,
        binding: &BrowserBinding,
    ) -> Result<Option<PendingFlow>> {
        let db = &txn.transaction();
        let row = lock_live_pending(db, &self.clock, flow, binding).await?;
        let flow = row.map(|(row, _)| pending(row));
        log_pending("lock_pending", flow.as_ref(), "locked");
        Ok(flow)
    }

    /// Moves the live pending flow `flow` of the browser `binding` to expire `lifetime` from now,
    /// never later than `cap` after its creation and never earlier than it already does (asking
    /// for mail keeps the flow alive for its link). The new expiry; `None` for an unknown,
    /// consumed or expired flow and for another browser's, with nothing written.
    ///
    /// # Errors
    ///
    /// [`super::ExternalAuthStoreError::Clock`] and [`super::ExternalAuthStoreError::Database`].
    pub(crate) async fn extend_pending_in<H>(
        &self,
        txn: &AuthTxn<'_, Flow, H>,
        flow: &FlowHash,
        binding: &BrowserBinding,
        lifetime: FlowLifetime,
        cap: FlowLifetime,
    ) -> Result<Option<DateTime<Utc>>> {
        let db = &txn.transaction();
        let Some((row, now)) = lock_live_pending(db, &self.clock, flow, binding).await? else {
            return Ok(None);
        };
        let wanted = now + TimeDelta::seconds(i64::from(lifetime.as_secs()));
        let capped = row.created_at + TimeDelta::seconds(i64::from(cap.as_secs()));
        let expires_at = wanted.min(capped).max(row.expires_at);
        if expires_at != row.expires_at {
            update_held::<pending_flow::Entity>(
                db,
                flow.as_str(),
                pending_flow::Column::ConsumedAt,
                |update| update.col_expr(pending_flow::Column::ExpiresAt, Expr::value(expires_at)),
            )
            .await?;
        }
        Ok(Some(expires_at))
    }

    /// The pending flow `flow` of the browser `binding` as stored, live or not, read without a
    /// lock: for an answer to a step repeated after it consumed the flow (G2). `None` for an
    /// unknown flow or another browser's.
    ///
    /// # Errors
    ///
    /// [`super::ExternalAuthStoreError::Database`].
    pub(crate) async fn find_pending(
        &self,
        flow: &FlowHash,
        binding: &BrowserBinding,
    ) -> Result<Option<PendingFlow>> {
        let row = pending_flow::Entity::find()
            .filter(pending_flow::Column::FlowHash.eq(flow.as_str()))
            .filter(pending_flow::Column::BrowserBindingHash.eq(binding.as_str()))
            .one(&self.db)
            .await
            .map_err(database)?;
        Ok(row.map(pending))
    }

    /// Whether a callback of `state` that took nothing may clear the browser's cookie bound to
    /// `binding`: the login flow is this browser's, and no flow on the binding is live any more
    /// ([`Self::cookie_spent`]). A consumed login flow whose callback left a pending flow (the
    /// link page, the mail step) shares its binding, so its cookie stays while that runs: a
    /// replayed callback URL clears nothing it still needs.
    ///
    /// # Errors
    ///
    /// [`super::ExternalAuthStoreError::Clock`] and [`super::ExternalAuthStoreError::Database`].
    pub(crate) async fn login_cookie_spent(
        &self,
        state: &StateHash,
        binding: &BrowserBinding,
    ) -> Result<bool> {
        let stored = login_flow::Entity::find()
            .filter(login_flow::Column::StateHash.eq(state.as_str()))
            .filter(login_flow::Column::BrowserBindingHash.eq(binding.as_str()))
            .one(&self.db)
            .await
            .map_err(database)?;
        if stored.is_none() {
            return Ok(false);
        }
        self.cookie_spent(binding).await
    }

    /// Whether a step of the pending flow `flow` that wrote nothing may clear the browser's cookie
    /// bound to `binding`: the flow is this browser's, and no flow on the binding is live any more
    /// ([`Self::cookie_spent`]).
    ///
    /// # Errors
    ///
    /// [`super::ExternalAuthStoreError::Clock`] and [`super::ExternalAuthStoreError::Database`].
    pub(crate) async fn pending_cookie_spent(
        &self,
        flow: &FlowHash,
        binding: &BrowserBinding,
    ) -> Result<bool> {
        let stored = pending_flow::Entity::find()
            .filter(pending_flow::Column::FlowHash.eq(flow.as_str()))
            .filter(pending_flow::Column::BrowserBindingHash.eq(binding.as_str()))
            .one(&self.db)
            .await
            .map_err(database)?;
        if stored.is_none() {
            return Ok(false);
        }
        self.cookie_spent(binding).await
    }

    /// Whether nothing live is bound to `binding` any more: no login flow and no pending flow on
    /// it is unconsumed and unexpired, read without a lock. A cookie is of use exactly while one
    /// is: the login flow until its callback, then the pending flow the callback left.
    async fn cookie_spent(&self, binding: &BrowserBinding) -> Result<bool> {
        let now = self
            .clock
            .now_unlocked(WaitBound::NoLock)
            .map_err(|_| ExternalAuthStoreError::Clock)?;
        let live_login = login_flow::Entity::find()
            .filter(login_flow::Column::BrowserBindingHash.eq(binding.as_str()))
            .filter(login_flow::Column::ConsumedAt.is_null())
            .filter(login_flow::Column::ExpiresAt.gt(now))
            .one(&self.db)
            .await
            .map_err(database)?;
        if live_login.is_some() {
            return Ok(false);
        }
        let live_pending = pending_flow::Entity::find()
            .filter(pending_flow::Column::BrowserBindingHash.eq(binding.as_str()))
            .filter(pending_flow::Column::ConsumedAt.is_null())
            .filter(pending_flow::Column::ExpiresAt.gt(now))
            .one(&self.db)
            .await
            .map_err(database)?;
        Ok(live_pending.is_none())
    }

    /// Consumes the live pending flow `flow` of the browser `binding` and returns it as it was. `None` for an unknown, consumed or expired flow and for another
    /// browser's, with nothing written. Of concurrent consumers, exactly one gets the flow.
    ///
    /// # Errors
    ///
    /// [`super::ExternalAuthStoreError::Clock`] and [`super::ExternalAuthStoreError::Database`].
    pub(crate) async fn consume_pending_in<H>(
        &self,
        txn: &AuthTxn<'_, Flow, H>,
        flow: &FlowHash,
        binding: &BrowserBinding,
    ) -> Result<Option<PendingFlow>> {
        let db = &txn.transaction();
        let Some((row, now)) = lock_live_pending(db, &self.clock, flow, binding).await? else {
            log_pending("consume_pending", None, "consumed");
            return Ok(None);
        };
        update_held::<pending_flow::Entity>(
            db,
            flow.as_str(),
            pending_flow::Column::ConsumedAt,
            |update| update.col_expr(pending_flow::Column::ConsumedAt, Expr::value(Some(now))),
        )
        .await?;
        let flow = pending(row);
        log_pending("consume_pending", Some(&flow), "consumed");
        Ok(Some(flow))
    }

    /// Deletes up to `limit` login and pending flows that expired by now, login flows first, in
    /// batches of at most 256 rows, and returns how many it deleted.
    /// Maintenance, outside any auth transaction (as `VerificationTokenStore::delete_expired`).
    /// Each table's part of a batch is a transaction of its own (#543): it reads the keys of the
    /// oldest expired rows, then deletes them one primary key at a time in key order
    /// (`aster_forge_db::lock::KeyOrdered`), each only if no other transaction holds it
    /// (`SKIP LOCKED`) and it is still expired under its lock. So it never waits for a step that
    /// holds a flow (a callback may lock one just before it expires, and a step that finds an
    /// expired flow locks it before it reads the clock): that row stays for a later run. On
    /// `SQLite` the transaction waits for the writer lock instead, within the busy timeout. A
    /// batch's login transaction commits before its pending transaction begins, so cleanup never
    /// holds a lock on one flow table while it touches the other, and two cleanups that select
    /// the same rows skip each other's instead of waiting.
    /// The recheck `expires_at <= now` is the only fence a row needs: rows are insert-once under
    /// a fresh 256-bit key (a taken key fails, never upserts) and later writes only set
    /// `consumed_at` or move `expires_at` of a live row ([`Self::extend_pending_in`]), never of an
    /// expired one, so a row selected as expired cannot be live again by the delete.
    /// Run it periodically: the tables are bounded only by the sign-ins started within the
    /// lifetimes plus what this has not removed yet.
    ///
    /// # Errors
    ///
    /// [`super::ExternalAuthStoreError::Clock`] and [`super::ExternalAuthStoreError::Database`];
    /// rows deleted before an error (a failed pending read included) stay deleted.
    pub(crate) async fn delete_expired(&self, limit: NonZeroU32) -> Result<u64> {
        let now = self
            .clock
            .now_unlocked(WaitBound::NoLock)
            .map_err(|_| ExternalAuthStoreError::Clock)?;
        let mut remaining = limit.get();
        let mut deleted = 0_u64;
        while remaining > 0 {
            let batch = remaining.min(DELETE_BATCH);
            // Login flows first, committed before the pending table is read: a failure there
            // returns the error but keeps the login flows already removed.
            let (mut read, mut removed) = delete_expired_batch::<login_flow::Entity>(
                &self.db,
                login_flow::Column::ExpiresAt,
                now,
                batch,
            )
            .await?;
            if read < batch {
                // The rest of the batch's budget goes to pending flows.
                let (pending_read, pending_removed) = delete_expired_batch::<pending_flow::Entity>(
                    &self.db,
                    pending_flow::Column::ExpiresAt,
                    now,
                    batch - read,
                )
                .await?;
                read += pending_read;
                removed = removed.saturating_add(pending_removed);
            }
            deleted = deleted.saturating_add(removed);
            // A short read: no expired row is left. A batch that deleted nothing is held whole by
            // other transactions (an overlapping cleanup deleting the same rows): reading it
            // again would only spend the budget.
            if read < batch || removed == 0 {
                break;
            }
            remaining -= batch;
        }
        aster_forge_logging::debug!(
            deleted,
            limit = limit.get(),
            "expired external auth flows deleted"
        );
        Ok(deleted)
    }
}

/// Deletes up to `limit` rows of the flow table `E` that expired by `now`, oldest first, in a
/// transaction of its own: reads their keys, then deletes, in key order, each that no other
/// transaction holds and that is still expired under its lock. How many keys it read, and how
/// many rows it deleted.
async fn delete_expired_batch<E>(
    db: &DatabaseConnection,
    expires_at: E::Column,
    now: DateTime<Utc>,
    limit: u32,
) -> Result<(u32, u64)>
where
    E: EntityTrait,
    E::PrimaryKey: PrimaryKeyTrait<ValueType = String>,
{
    with_transaction(db, async |txn| -> Result<(u32, u64)> {
        let keys: Vec<String> = E::find()
            .select_only()
            .columns(E::PrimaryKey::iter().map(PrimaryKeyToColumn::into_column))
            .filter(expires_at.lte(now))
            .order_by_asc(expires_at)
            .limit(u64::from(limit))
            .into_tuple()
            .all(txn)
            .await
            .map_err(database)?;
        if keys.is_empty() {
            return Ok((0, 0));
        }
        let read = u32::try_from(keys.len()).unwrap_or(limit);
        let removed = KeyOrdered::rows(E::find().filter(by_key::<E>(|key| {
            key.is_in(keys.iter().map(String::as_str))
        })))
        .skip_locked()
        .recheck(Condition::all().add(expires_at.lte(now)))
        .delete(txn)
        .await
        .map_err(database)?;
        Ok((read, removed))
    })
    .await
}

/// The condition `on` makes of the primary key of the flow table `E`, its one text column
/// (`state_hash`, `flow_hash`; a `String` key is never a tuple).
fn by_key<E: EntityTrait>(on: impl Fn(E::Column) -> Expr) -> Condition {
    E::PrimaryKey::iter()
        .map(PrimaryKeyToColumn::into_column)
        .fold(Condition::all(), |condition, key| condition.add(on(key)))
}

/// Writes the one row of the flow table `E` whose primary key is `key`, if `unconsumed` is still
/// `NULL`, with what `set` adds: for a step that already holds the row's lock (it locked the row
/// to decide), so the write takes no lock in another order.
async fn update_held<E>(
    db: &impl InTransaction,
    key: &str,
    unconsumed: E::Column,
    set: impl FnOnce(UpdateMany<E>) -> UpdateMany<E>,
) -> Result<()>
where
    E: EntityTrait,
    E::PrimaryKey: PrimaryKeyTrait<ValueType = String>,
{
    #[expect(
        clippy::disallowed_methods,
        reason = "#543 one-row exemption: one flow by its full primary key, fenced on consumed_at, under the lock the caller holds"
    )]
    let update = E::update_many();
    set(update)
        .filter(by_key::<E>(|column| column.eq(key)))
        .filter(unconsumed.is_null())
        .exec(db)
        .await
        .map_err(database)?;
    Ok(())
}

/// Locks the pending flow `flow` of the browser `binding`, reads the clock under that lock, and
/// returns the row and the reading if it is neither consumed nor expired.
async fn lock_live_pending(
    db: &impl InTransaction,
    clock: &Clock,
    flow: &FlowHash,
    binding: &BrowserBinding,
) -> Result<Option<(pending_flow::Model, DateTime<Utc>)>> {
    let key = Condition::all()
        .add(pending_flow::Column::FlowHash.eq(flow.as_str()))
        .add(pending_flow::Column::BrowserBindingHash.eq(binding.as_str()));
    let row = pending_flow::Entity::find()
        .filter(key)
        .one_for_update(db)
        .await
        .map_err(database)?;
    aster_forge_db::pause_point!("external_auth_pending_flows.locked");
    let LockedOne::Found(row) = row else {
        return Ok(None);
    };
    let now = clock.now(&row).map_err(|_| ExternalAuthStoreError::Clock)?;
    let row = row.into_row();
    Ok((row.consumed_at.is_none() && now < row.expires_at).then_some((row, now)))
}

fn pending(row: pending_flow::Model) -> PendingFlow {
    PendingFlow {
        flow: FlowHash::stored(row.flow_hash),
        binding: BrowserBinding::stored(row.browser_binding_hash),
        provider: ProviderId::new(row.provider_id),
        namespace: IdentityNamespace::stored(row.identity_namespace),
        subject: IdentitySubject::stored(row.subject),
        provider_email: row.provider_email,
        display_name: row.display_name,
        preferred_username: row.preferred_username,
        return_path: row.return_path,
        created_at: row.created_at,
        expires_at: row.expires_at,
    }
}
