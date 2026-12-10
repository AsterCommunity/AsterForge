//! The login and pending flow tables and their store: crate-private, used only by the sign-in
//! kernel.
#![cfg_attr(
    not(any(feature = "flows", all(test, feature = "migrations"))),
    expect(
        dead_code,
        reason = "only the sign-in kernel (feature `flows`) and the store's tests call these"
    )
)]

#[cfg(all(test, feature = "migrations"))]
use std::num::NonZeroU32;

use aster_forge_auth::stage::Flow;
use aster_forge_auth::{AccountId, AuthTxn};
use aster_forge_db::clock::Clock;
#[cfg(all(test, feature = "migrations"))]
use aster_forge_db::clock::WaitBound;
use aster_forge_db::lock::{Inserted, LockedOne, LockingSelect as _, insert_locked};
use aster_forge_db::schema::{ForgeStore, TableSpec, Verified};
use aster_forge_db::transaction::InTransaction;
use aster_forge_db::{DatabaseErrorKind, DbError};
use aster_forge_utils::reverse_dns::ReverseDns;
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait as _, Condition, DatabaseConnection, EntityTrait, QueryFilter as _, Set,
};
#[cfg(all(test, feature = "migrations"))]
use sea_orm::{QueryOrder as _, QuerySelect as _};

use super::identifiers::{IdentityNamespace, IdentitySubject, ProviderId};
use super::identities::link::SNAPSHOT_MAX_BYTES;
use super::{
    DOMAIN, ExternalAuthField, ExternalAuthStoreError, Result, check_text, database, login_flow,
    pending_flow,
};

mod values;

pub(crate) use values::{BrowserBinding, FlowHash, FlowLifetime, StateHash};

/// The longest nonce, in bytes.
const NONCE_MAX_BYTES: usize = 512;
/// The longest PKCE verifier, in bytes (RFC 7636 allows 128 characters).
const PKCE_VERIFIER_MAX_BYTES: usize = 256;
/// The longest redirect URI or return path, in bytes.
const URI_MAX_BYTES: usize = 2048;
#[cfg_attr(
    not(all(test, feature = "migrations")),
    expect(
        dead_code,
        reason = "the mail step and the link page use it (K8); TODO(K8): remove"
    )
)]
/// Rows [`ExternalAuthFlowStore::delete_expired`] deletes per statement.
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

#[cfg_attr(
    not(all(test, feature = "migrations")),
    expect(
        dead_code,
        reason = "the mail step and the link page use it (K8); TODO(K8): remove"
    )
)]
/// The outcome of a step on a pending flow that may be closed.
fn log_pending(operation: &'static str, flow: Option<&PendingFlow>, found: &'static str) {
    log_flow(
        operation,
        flow.map(|flow| flow.provider),
        if flow.is_some() { found } else { "closed" },
    );
}

const OFFER_CONFIRMED_EMAIL: &str = "confirmed_email";
const OFFER_PASSWORD: &str = "password";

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
    binding: BrowserBinding,
    provider: ProviderId,
    nonce: Option<String>,
    pkce_verifier: Option<String>,
    redirect_uri: String,
    return_path: String,
    created_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
}

impl LoginFlow {
    // TODO(K8): the mail step and the link page call it; until then only the store's tests.
    #[cfg(all(test, feature = "migrations"))]
    /// The browser that started the sign-in.
    pub(crate) const fn binding(&self) -> &BrowserBinding {
        &self.binding
    }

    pub(crate) const fn provider(&self) -> ProviderId {
        self.provider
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

    // TODO(K8): the mail step and the link page call it; until then only the store's tests.
    #[cfg(all(test, feature = "migrations"))]
    pub(crate) const fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }

    // TODO(K8): the mail step and the link page call it; until then only the store's tests.
    #[cfg(all(test, feature = "migrations"))]
    pub(crate) const fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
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

/// Why a pending flow's identity may be linked to an account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LinkOffer {
    /// The account holds the confirmed email `email`, which the completion checks again.
    ConfirmedEmail { account: AccountId, email: String },
    /// The account's password was verified.
    Password { account: AccountId },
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
    /// `None` until offered. A stored offer of a shape this store does not write (an unknown
    /// basis, a confirmed-email offer without a valid email, a password offer with one) reads as
    /// `None`: no offer, no link.
    pub(crate) offer: Option<LinkOffer>,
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
    #[cfg_attr(
        not(all(test, feature = "migrations")),
        expect(
            dead_code,
            reason = "the mail step and the link page use it (K8); TODO(K8): remove"
        )
    )]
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
    value.map_or(Ok(()), |value| check_text(field, value, max_bytes, false))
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
            false,
        )?;
        check_text(
            ExternalAuthField::ReturnPath,
            flow.return_path,
            URI_MAX_BYTES,
            false,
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
            .filter(key.clone())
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
        #[expect(
            clippy::disallowed_methods,
            reason = "pending #543 PR3: one login flow by its key, fenced on consumed_at"
        )]
        login_flow::Entity::update_many()
            .col_expr(login_flow::Column::ConsumedAt, Expr::value(Some(now)))
            .filter(key)
            .filter(login_flow::Column::ConsumedAt.is_null())
            .exec(db)
            .await
            .map_err(database)?;
        log_flow(
            "consume_login",
            Some(ProviderId::new(row.provider_id)),
            "consumed",
        );
        Ok(Some(LoginFlow {
            binding: BrowserBinding::stored(row.browser_binding_hash),
            provider: ProviderId::new(row.provider_id),
            nonce: row.nonce,
            pkce_verifier: row.pkce_verifier,
            redirect_uri: row.redirect_uri,
            return_path: row.return_path,
            created_at: row.created_at,
            expires_at: row.expires_at,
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
            offer_account_id: None,
            offer_basis: None,
            offer_email: None,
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

    // TODO(K8): the mail step and the link page call it; until then only the store's tests.
    #[cfg(all(test, feature = "migrations"))]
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

    // TODO(K8): the mail step and the link page call it; until then only the store's tests.
    #[cfg(all(test, feature = "migrations"))]
    /// Records `offer` on the live pending flow `flow` of the browser `binding`, replacing an
    /// earlier offer, and returns the flow with it. `None` (the flow is closed) for an unknown,
    /// consumed or expired flow and for another browser's, with nothing written.
    ///
    /// # Errors
    ///
    /// [`super::ExternalAuthStoreError::InvalidEntry`] for an offer email its column cannot hold;
    /// [`super::ExternalAuthStoreError::Clock`] and [`super::ExternalAuthStoreError::Database`].
    pub(crate) async fn offer_in<H>(
        &self,
        txn: &AuthTxn<'_, Flow, H>,
        flow: &FlowHash,
        binding: &BrowserBinding,
        offer: LinkOffer,
    ) -> Result<Option<PendingFlow>> {
        let (account, basis, email) = match &offer {
            LinkOffer::ConfirmedEmail { account, email } => {
                check_text(ExternalAuthField::Email, email, SNAPSHOT_MAX_BYTES, false)?;
                (*account, OFFER_CONFIRMED_EMAIL, Some(email.clone()))
            }
            LinkOffer::Password { account } => (*account, OFFER_PASSWORD, None),
        };
        let db = &txn.transaction();
        let Some((mut row, _)) = lock_live_pending(db, &self.clock, flow, binding).await? else {
            log_pending("offer", None, "offered");
            return Ok(None);
        };
        #[expect(
            clippy::disallowed_methods,
            reason = "pending #543 PR3: one pending flow by its flow hash"
        )]
        pending_flow::Entity::update_many()
            .col_expr(
                pending_flow::Column::OfferAccountId,
                Expr::value(Some(account.get())),
            )
            .col_expr(pending_flow::Column::OfferBasis, Expr::value(Some(basis)))
            .col_expr(pending_flow::Column::OfferEmail, Expr::value(email.clone()))
            .filter(pending_flow::Column::FlowHash.eq(flow.as_str()))
            .exec(db)
            .await
            .map_err(database)?;
        row.offer_account_id = Some(account.get());
        row.offer_basis = Some(basis.to_owned());
        row.offer_email = email;
        let flow = pending(row);
        log_pending("offer", Some(&flow), "offered");
        Ok(Some(flow))
    }

    // TODO(K8): the mail step and the link page call it; until then only the store's tests.
    #[cfg(all(test, feature = "migrations"))]
    /// Consumes the live pending flow `flow` of the browser `binding` and returns it as it was
    /// (with its offer, if any). `None` for an unknown, consumed or expired flow and for another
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
        #[expect(
            clippy::disallowed_methods,
            reason = "pending #543 PR3: one pending flow by its flow hash, fenced on consumed_at"
        )]
        pending_flow::Entity::update_many()
            .col_expr(pending_flow::Column::ConsumedAt, Expr::value(Some(now)))
            .filter(pending_flow::Column::FlowHash.eq(flow.as_str()))
            .filter(pending_flow::Column::ConsumedAt.is_null())
            .exec(db)
            .await
            .map_err(database)?;
        let flow = pending(row);
        log_pending("consume_pending", Some(&flow), "consumed");
        Ok(Some(flow))
    }

    // TODO(K8): the mail step and the link page call it; until then only the store's tests.
    #[cfg(all(test, feature = "migrations"))]
    /// Deletes up to `limit` login and pending flows that expired by now, login flows first, in
    /// batches of at most 256 rows, and returns how many it deleted. Each delete commits on its
    /// own, and a batch deletes its login flows before it reads the pending flows that fill the
    /// rest of it.
    /// Maintenance, outside any auth transaction (as `VerificationTokenStore::delete_expired`).
    /// A delete can still wait for an auth transaction: a callback may lock a flow just before it
    /// expires and hold it past that, and a step that finds an expired flow locks it before it
    /// reads the clock. A delete of that row then waits for that transaction, for at most its
    /// duration (on `SQLite`, every write transaction holds the writer lock, so any of them can
    /// hold up a delete for its duration, within the busy timeout). It cannot deadlock with it or
    /// invert the lock order: every statement here runs on its own and commits at once, and a
    /// batch's login delete has committed before it reads the pending table, so cleanup never
    /// holds a lock on one flow table while it waits for the other.
    /// The delete repeats `expires_at <= now`: the select and the delete are separate statements
    /// with no shared snapshot, and the delete may run after such a wait, so it removes only rows
    /// the condition holds for when it runs, instead of trusting the keys an earlier statement
    /// returned. It needs no fence beyond that: rows are insert-once under a fresh 256-bit key (a
    /// taken key fails, never upserts) and later writes only set `consumed_at` or the offer
    /// columns, never `expires_at`, so a row selected as expired cannot be live again by the
    /// delete.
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
            .now_unlocked(WaitBound::RowLocksOf(
                "an external sign-in step that locked a flow before it expired",
            ))
            .map_err(|_| ExternalAuthStoreError::Clock)?;
        let mut remaining = limit.get();
        let mut deleted = 0;
        while remaining > 0 {
            let batch = remaining.min(DELETE_BATCH);
            // Login flows first, deleted (and committed) before the pending table is read: a
            // failure there returns the error but keeps the login flows already removed.
            let keys: Vec<String> = login_flow::Entity::find()
                .select_only()
                .column(login_flow::Column::StateHash)
                .filter(login_flow::Column::ExpiresAt.lte(now))
                .order_by_asc(login_flow::Column::ExpiresAt)
                .limit(u64::from(batch))
                .into_tuple()
                .all(&self.db)
                .await
                .map_err(database)?;
            let mut found = keys.len();
            if !keys.is_empty() {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "pending #543 PR3: several rows: an expired batch by a key list"
                )]
                let removed = login_flow::Entity::delete_many()
                    .filter(login_flow::Column::StateHash.is_in(keys))
                    .filter(login_flow::Column::ExpiresAt.lte(now))
                    .exec(&self.db)
                    .await
                    .map_err(database)?;
                deleted += removed.rows_affected;
            }
            if found < batch as usize {
                // The rest of the batch's budget goes to pending flows.
                let pending_keys: Vec<String> = pending_flow::Entity::find()
                    .select_only()
                    .column(pending_flow::Column::FlowHash)
                    .filter(pending_flow::Column::ExpiresAt.lte(now))
                    .order_by_asc(pending_flow::Column::ExpiresAt)
                    .limit(u64::from(batch) - found as u64)
                    .into_tuple()
                    .all(&self.db)
                    .await
                    .map_err(database)?;
                found += pending_keys.len();
                if !pending_keys.is_empty() {
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "pending #543 PR3: several rows: an expired batch by a key list"
                    )]
                    let removed = pending_flow::Entity::delete_many()
                        .filter(pending_flow::Column::FlowHash.is_in(pending_keys))
                        .filter(pending_flow::Column::ExpiresAt.lte(now))
                        .exec(&self.db)
                        .await
                        .map_err(database)?;
                    deleted += removed.rows_affected;
                }
            }
            if found < batch as usize {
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

#[cfg_attr(
    not(all(test, feature = "migrations")),
    expect(
        dead_code,
        reason = "the mail step and the link page use it (K8); TODO(K8): remove"
    )
)]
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
    let offer = match (
        row.offer_account_id,
        row.offer_basis.as_deref(),
        row.offer_email,
    ) {
        // Exactly the shapes `offer_in` writes: a confirmed email it would accept, or no email
        // with a password offer.
        (Some(account), Some(OFFER_CONFIRMED_EMAIL), Some(email))
            if check_text(ExternalAuthField::Email, &email, SNAPSHOT_MAX_BYTES, false).is_ok() =>
        {
            Some(LinkOffer::ConfirmedEmail {
                account: AccountId::new(account),
                email,
            })
        }
        (Some(account), Some(OFFER_PASSWORD), None) => Some(LinkOffer::Password {
            account: AccountId::new(account),
        }),
        _ => None,
    };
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
        offer,
        created_at: row.created_at,
        expires_at: row.expires_at,
    }
}
