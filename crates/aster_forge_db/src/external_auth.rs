//! Persistence of external sign-in flows and linked identities.
//!
//! Three Forge-owned tables back the external-auth account-flow kernel
//! (`aster_forge_auth_account`):
//!
//! - `aster_forge_external_auth_login_flows`: one row per started sign-in, keyed by the
//!   hash of the OAuth `state`, bound to the starting browser by the hash of a
//!   binding secret, single use.
//! - `aster_forge_external_auth_pending_flows`: a sign-in that could not finish at the
//!   callback (email verification, password link, or a link that must wait for
//!   the account's full authentication), keyed by the hash of a flow token.
//! - `aster_forge_external_auth_identities`: the link between a provider identity
//!   (namespace and subject) and an account, keyed by the hash of the pair so
//!   one identity links to at most one account.
//!
//! Only hashes of `state`, binding secrets and flow tokens are stored. Every
//! operation runs on the caller's connection, so it joins the caller's
//! transaction. The kernel owns the semantics; this module owns the rows.
//!
//! Products never build these rows, query them or run SQL against these
//! tables: they go through `ExternalAccountFlows` (and its listing, unlinking
//! and cleanup operations), which owns them. The table names and builders
//! exist for `aster_forge_db_migration` only.

use chrono::{DateTime, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DatabaseTransaction, EntityTrait, QueryFilter,
    QueryOrder, Set,
};

use crate::DbError;
use crate::lock::LockingSelect;
use crate::schema::{
    external_auth_identities as identities, external_auth_login_flows as login_flows,
    external_auth_pending_flows as pending_flows,
};

/// Longest stored redirect URI or return path, in bytes.
pub const MAX_EXTERNAL_AUTH_URL_LEN: usize = 2048;
/// Longest stored identity namespace or subject, in bytes.
pub const MAX_EXTERNAL_AUTH_IDENTITY_PART_LEN: usize = 512;
/// Longest account key, in bytes.
pub const MAX_EXTERNAL_AUTH_ACCOUNT_KEY_LEN: usize = 191;

/// An account as the external-auth tables store it: the product's account id
/// in its canonical text form. 1 to [`MAX_EXTERNAL_AUTH_ACCOUNT_KEY_LEN`]
/// bytes without surrounding whitespace or control characters, so it
/// compares byte for byte on every backend (`MySQL`'s binary collation
/// ignores trailing spaces, which could otherwise merge two accounts).
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct AccountKey(String);

impl std::fmt::Debug for AccountKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("AccountKey(..)")
    }
}

impl AccountKey {
    /// Validates an account key.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidAccountKey`] when it is empty, too long, or has
    /// surrounding whitespace or control characters.
    pub fn new(account: impl Into<String>) -> Result<Self, InvalidAccountKey> {
        let account = account.into();
        if account.is_empty()
            || account.len() > MAX_EXTERNAL_AUTH_ACCOUNT_KEY_LEN
            || account.trim() != account
            || account.chars().any(char::is_control)
        {
            return Err(InvalidAccountKey);
        }
        Ok(Self(account))
    }

    /// The key as stored.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// An account id that does not fit an [`AccountKey`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid external auth account key")]
pub struct InvalidAccountKey;

macro_rules! sha256_key {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, PartialEq, Eq, Hash)]
        pub struct $name(String);

        impl $name {
            /// The stored hex form.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }

            /// Parses the stored hex form (64 lowercase hex digits), for an id
            /// kept across requests; `None` for anything else.
            #[must_use]
            pub fn parse(hex: &str) -> Option<Self> {
                (hex.len() == 64 && hex.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')))
                    .then(|| Self(hex.to_string()))
            }
        }

        impl std::fmt::Debug for $name {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str(concat!(stringify!($name), "(..)"))
            }
        }
    };
}

sha256_key! {
    /// SHA-256 of an OAuth `state`: the key of a started sign-in.
    StateHash
}
sha256_key! {
    /// SHA-256 of a browser binding secret: ties a flow to the browser that
    /// started it.
    BrowserBinding
}
sha256_key! {
    /// SHA-256 of a pending-flow token: the key of a pending flow.
    FlowHash
}
sha256_key! {
    /// The stable id of a provider identity: SHA-256 of the namespace's byte
    /// length, a colon, the namespace and the subject. The length prefix
    /// keeps every (namespace, subject) pair distinct, whatever characters
    /// either contains.
    IdentityHash
}

impl StateHash {
    /// The hash of a `state` the driver issued or the provider returned.
    #[must_use]
    pub fn of(state: &str) -> Self {
        Self(aster_forge_crypto::sha256_hex(state.as_bytes()))
    }
}

impl BrowserBinding {
    /// The hash of a binding secret.
    #[must_use]
    pub fn of(secret: &str) -> Self {
        Self(aster_forge_crypto::sha256_hex(secret.as_bytes()))
    }
}

impl FlowHash {
    /// The hash of a flow token.
    #[must_use]
    pub fn of(token: &str) -> Self {
        Self(aster_forge_crypto::sha256_hex(token.as_bytes()))
    }
}

impl IdentityHash {
    /// The id of the identity `subject` in `identity_namespace`.
    #[must_use]
    pub fn of(identity_namespace: &str, subject: &str) -> Self {
        Self(aster_forge_crypto::sha256_hex(
            format!("{}:{identity_namespace}{subject}", identity_namespace.len()).as_bytes(),
        ))
    }
}

/// A started sign-in, as stored.
#[derive(Clone, PartialEq, Eq)]
pub struct LoginFlowRecord {
    /// Hash of the OAuth `state`.
    pub state: StateHash,
    /// Hash of the browser binding secret.
    pub browser: BrowserBinding,
    /// The provider the flow started with.
    pub provider_key: String,
    /// OIDC nonce, if the driver issued one.
    pub nonce: Option<String>,
    /// PKCE verifier, if the driver issued one.
    pub pkce_verifier: Option<String>,
    /// Redirect URI sent to the provider.
    pub redirect_uri: String,
    /// Normalized in-app return path.
    pub return_path: String,
    /// When the flow stops being accepted.
    pub expires_at: DateTime<Utc>,
}

impl std::fmt::Debug for LoginFlowRecord {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LoginFlowRecord")
            .field("provider_key", &self.provider_key)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// A sign-in waiting for email verification, a password link or the
/// account's full authentication: what is stored when it is created. `Debug`
/// shows the provider and expiry only.
#[derive(Clone, PartialEq, Eq)]
pub struct PendingFlow {
    /// Hash of the flow token.
    pub flow: FlowHash,
    /// Hash of the browser binding secret.
    pub browser: BrowserBinding,
    /// The provider of the identity.
    pub provider_key: String,
    /// The identity's namespace (issuer).
    pub identity_namespace: String,
    /// The identity's subject.
    pub subject: String,
    /// The address the provider asserted as verified when the flow started:
    /// the evidence a `require_email_verified` or domain policy is checked
    /// against later (a mailed link or a password is not provider evidence).
    pub provider_email: Option<String>,
    /// Display name reported by the provider.
    pub display_name: Option<String>,
    /// Preferred username reported by the provider.
    pub preferred_username: Option<String>,
    /// Normalized in-app return path.
    pub return_path: String,
    /// When the flow stops being accepted.
    pub expires_at: DateTime<Utc>,
}

/// A live pending flow as read back: the flow and the link offered on it, if
/// any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingFlowRecord {
    /// The flow.
    pub flow: PendingFlow,
    /// The link offered to one account, which only that account may complete.
    pub offer: Option<LinkOffer>,
}

/// A pending link offered to one account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkOffer {
    /// The account the link was offered to.
    pub account: AccountKey,
    /// What the offer rests on.
    pub basis: LinkBasis,
}

/// What a link offer rests on. `Debug` hides the address.
#[derive(Clone, PartialEq, Eq)]
pub enum LinkBasis {
    /// The account's confirmed address (provider-verified, or verified by
    /// mail); the completing account must still have it confirmed.
    ConfirmedEmail(String),
    /// The account's local password; no address is tied to the link.
    Password,
}

impl std::fmt::Debug for PendingFlow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PendingFlow")
            .field("provider_key", &self.provider_key)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for LinkBasis {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::ConfirmedEmail(_) => "ConfirmedEmail(..)",
            Self::Password => "Password",
        })
    }
}

impl std::fmt::Debug for NewIdentity {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NewIdentity")
            .field("provider_key", &self.provider_key)
            .field("linked_at", &self.linked_at)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for IdentityRecord {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IdentityRecord")
            .field("identity", &self.identity)
            .field("provider_key", &self.provider_key)
            .field("created_at", &self.created_at)
            .field("last_login_at", &self.last_login_at)
            .finish_non_exhaustive()
    }
}

/// Whether [`ExternalAuthFlowStore::offer_link`] left the offer standing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum OfferOutcome {
    /// The live flow now carries the offer.
    Offered,
    /// The flow was consumed or expired meanwhile; nothing was offered.
    FlowClosed,
}

/// A link to store. `Debug` shows the provider only.
#[derive(Clone, PartialEq, Eq)]
pub struct NewIdentity {
    /// The account to link to.
    pub account: AccountKey,
    /// The provider it is linked through.
    pub provider_key: String,
    /// The identity's namespace (issuer).
    pub identity_namespace: String,
    /// The identity's subject.
    pub subject: String,
    /// The provider's email at this sign-in.
    pub email_snapshot: Option<String>,
    /// The provider's display name at this sign-in.
    pub display_name_snapshot: Option<String>,
    /// When the link is made (also its first sign-in).
    pub linked_at: DateTime<Utc>,
}

/// Who holds an identity after [`ExternalAuthFlowStore::insert_identity`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum IdentityOwner {
    /// The account the call linked (now or earlier).
    ThisAccount,
    /// Another account linked it first.
    OtherAccount,
}

/// Whether [`ExternalAuthFlowStore::touch_identity`] recorded the sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum IdentityTouch {
    /// The identity is still linked to the account; the sign-in is recorded.
    Recorded,
    /// The identity was unlinked or relinked (to another account or through
    /// another provider) since it was read; the sign-in must not proceed.
    NoLongerLinked,
}

/// A linked identity, as stored. `Debug` shows the id, provider and times
/// only.
#[derive(Clone, PartialEq, Eq)]
pub struct IdentityRecord {
    /// The identity's stable id.
    pub identity: IdentityHash,
    /// The account it links to.
    pub account: AccountKey,
    /// The provider it was linked through.
    pub provider_key: String,
    /// The identity's namespace (issuer).
    pub identity_namespace: String,
    /// The identity's subject.
    pub subject: String,
    /// The provider's email at the last sign-in.
    pub email_snapshot: Option<String>,
    /// The provider's display name at the last sign-in.
    pub display_name_snapshot: Option<String>,
    /// When the link was created.
    pub created_at: DateTime<Utc>,
    /// When the identity last signed in.
    pub last_login_at: Option<DateTime<Utc>>,
}

/// Errors of [`ExternalAuthFlowStore`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ExternalAuthStoreError {
    /// The database lacks a Forge-owned external-auth table or column: the
    /// Forge migrations have not run (`aster_forge_db_migration::run_product_migrations`).
    #[error("external auth schema is missing {0}; run the Forge migrations")]
    SchemaOutdated(crate::SchemaGap),
    /// A database operation failed.
    #[error(transparent)]
    Database(#[from] DbError),
}

impl crate::SchemaOutdatedError for ExternalAuthStoreError {
    fn into_schema_gap(self) -> Result<crate::SchemaGap, Self> {
        match self {
            Self::SchemaOutdated(gap) => Ok(gap),
            other => Err(other),
        }
    }
}

impl From<sea_orm::DbErr> for ExternalAuthStoreError {
    fn from(error: sea_orm::DbErr) -> Self {
        Self::Database(DbError::from(error))
    }
}

/// Rows of the external-auth tables. Built once at startup with
/// [`connect`](Self::connect), which checks every column the store reads or
/// writes: a store value exists only for a verified schema, so no operation
/// checks it again. Share clones; use the store with the database it was
/// connected to.
#[derive(Clone, Debug)]
pub struct ExternalAuthFlowStore {
    _verified: (),
}

impl ExternalAuthFlowStore {
    /// The store for `db`, once the database has every table and column the
    /// store uses.
    ///
    /// # Errors
    ///
    /// Returns [`ExternalAuthStoreError::SchemaOutdated`] naming the missing
    /// table or columns, or a database error.
    pub async fn connect<C: ConnectionTrait>(db: &C) -> Result<Self, ExternalAuthStoreError> {
        for (table, columns) in [
            (login_flows::TABLE, login_flows::COLUMNS),
            (pending_flows::TABLE, pending_flows::COLUMNS),
            (identities::TABLE, identities::COLUMNS),
        ] {
            if let Some(gap) = crate::schema::missing(db, table, columns).await? {
                return Err(ExternalAuthStoreError::SchemaOutdated(gap));
            }
        }
        Ok(Self { _verified: () })
    }

    /// Stores a started sign-in.
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn insert_login_flow<C: ConnectionTrait>(
        &self,
        db: &C,
        flow: LoginFlowRecord,
        now: DateTime<Utc>,
    ) -> Result<(), ExternalAuthStoreError> {
        login::Entity::insert(login::ActiveModel {
            state_hash: Set(flow.state.0),
            browser_binding_hash: Set(flow.browser.0),
            provider_key: Set(flow.provider_key),
            nonce: Set(flow.nonce),
            pkce_verifier: Set(flow.pkce_verifier),
            redirect_uri: Set(flow.redirect_uri),
            return_path: Set(flow.return_path),
            created_at: Set(micros(now)),
            expires_at: Set(micros(flow.expires_at)),
            consumed_at: Set(None),
        })
        .exec_without_returning(db)
        .await?;
        Ok(())
    }

    /// Consumes the live sign-in of `state` started by the browser `browser`.
    /// `None` when unknown, bound to another browser, expired
    /// (`now >= expires_at`) or already consumed; of concurrent callbacks
    /// exactly one gets `Some`.
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn consume_login_flow(
        &self,
        txn: &DatabaseTransaction,
        state: &StateHash,
        browser: &BrowserBinding,
        now: DateTime<Utc>,
    ) -> Result<Option<LoginFlowRecord>, ExternalAuthStoreError> {
        let now = micros(now);
        let live = || {
            Condition::all()
                .add(login::Column::StateHash.eq(state.as_str()))
                .add(login::Column::BrowserBindingHash.eq(browser.as_str()))
                .add(login::Column::ConsumedAt.is_null())
                .add(login::Column::ExpiresAt.gt(now))
        };
        let Some(row) = login::Entity::find().filter(live()).one(txn).await? else {
            return Ok(None);
        };
        crate::pause_point!("external_auth.consume_login.after_read");
        let consumed = login::Entity::update_many()
            .col_expr(login::Column::ConsumedAt, Expr::value(Some(now)))
            .filter(live())
            .exec(txn)
            .await?;
        Ok((consumed.rows_affected == 1).then(|| row.into_record()))
    }

    /// Stores a pending flow, without an offer.
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn insert_pending_flow<C: ConnectionTrait>(
        &self,
        db: &C,
        flow: PendingFlow,
        now: DateTime<Utc>,
    ) -> Result<(), ExternalAuthStoreError> {
        pending::Entity::insert(pending::ActiveModel {
            flow_hash: Set(flow.flow.0),
            browser_binding_hash: Set(flow.browser.0),
            provider_key: Set(flow.provider_key),
            identity_namespace: Set(flow.identity_namespace),
            subject: Set(flow.subject),
            email: Set(None),
            link_account: Set(None),
            provider_email: Set(flow.provider_email),
            display_name: Set(flow.display_name),
            preferred_username: Set(flow.preferred_username),
            return_path: Set(flow.return_path),
            created_at: Set(micros(now)),
            expires_at: Set(micros(flow.expires_at)),
            consumed_at: Set(None),
        })
        .exec_without_returning(db)
        .await?;
        Ok(())
    }

    /// The live pending flow `flow` bound to `browser`, read without a lock.
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn find_pending_flow<C: ConnectionTrait>(
        &self,
        db: &C,
        flow: &FlowHash,
        browser: &BrowserBinding,
        now: DateTime<Utc>,
    ) -> Result<Option<PendingFlowRecord>, ExternalAuthStoreError> {
        Ok(live_pending(flow, browser, now)
            .one(db)
            .await?
            .map(pending::Model::into_record))
    }

    /// As [`find_pending_flow`](Self::find_pending_flow), locking the row
    /// (`FOR UPDATE`) until the caller's transaction ends.
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn lock_pending_flow(
        &self,
        txn: &DatabaseTransaction,
        flow: &FlowHash,
        browser: &BrowserBinding,
        now: DateTime<Utc>,
    ) -> Result<Option<PendingFlowRecord>, ExternalAuthStoreError> {
        Ok(live_pending(flow, browser, now)
            .one_for_update(txn)
            .await?
            .map(pending::Model::into_record))
    }

    /// Offers a live pending flow's link to one account. A later offer
    /// replaces an earlier one. The outcome is read back, so it does not
    /// depend on how a backend counts unchanged rows.
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn offer_link(
        &self,
        txn: &DatabaseTransaction,
        flow: &FlowHash,
        offer: &LinkOffer,
        now: DateTime<Utc>,
    ) -> Result<OfferOutcome, ExternalAuthStoreError> {
        let now = micros(now);
        let live = || {
            Condition::all()
                .add(pending::Column::FlowHash.eq(flow.as_str()))
                .add(pending::Column::ConsumedAt.is_null())
                .add(pending::Column::ExpiresAt.gt(now))
        };
        let email = match &offer.basis {
            LinkBasis::ConfirmedEmail(email) => Some(email.clone()),
            LinkBasis::Password => None,
        };
        pending::Entity::update_many()
            .col_expr(
                pending::Column::LinkAccount,
                Expr::value(Some(offer.account.0.clone())),
            )
            .col_expr(pending::Column::Email, Expr::value(email))
            .filter(live())
            .exec(txn)
            .await?;
        // A locking read, like `insert_identity`'s: it sees a consumption
        // another transaction committed in between, even under MySQL's
        // repeatable read, and holds the row until the caller's transaction
        // ends.
        let standing = pending::Entity::find()
            .filter(live())
            .one_for_update(txn)
            .await?
            .and_then(|row| row.into_record().offer);
        Ok(if standing.as_ref() == Some(offer) {
            OfferOutcome::Offered
        } else {
            OfferOutcome::FlowClosed
        })
    }

    /// Consumes a live pending flow; `false` when it was consumed, expired or
    /// is unknown. Of concurrent consumers exactly one gets `true`.
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn consume_pending_flow(
        &self,
        txn: &DatabaseTransaction,
        flow: &FlowHash,
        now: DateTime<Utc>,
    ) -> Result<bool, ExternalAuthStoreError> {
        let now = micros(now);
        let consumed = pending::Entity::update_many()
            .col_expr(pending::Column::ConsumedAt, Expr::value(Some(now)))
            .filter(pending::Column::FlowHash.eq(flow.as_str()))
            .filter(pending::Column::ConsumedAt.is_null())
            .filter(pending::Column::ExpiresAt.gt(now))
            .exec(txn)
            .await?;
        Ok(consumed.rows_affected == 1)
    }

    /// The identity `subject` of `identity_namespace`, if linked.
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn find_identity<C: ConnectionTrait>(
        &self,
        db: &C,
        identity_namespace: &str,
        subject: &str,
    ) -> Result<Option<IdentityRecord>, ExternalAuthStoreError> {
        Ok(
            identity::Entity::find_by_id(IdentityHash::of(identity_namespace, subject).0)
                .one(db)
                .await?
                .map(identity::Model::into_record),
        )
    }

    /// Links an identity to an account unless the identity is already
    /// linked, and reports who holds it afterwards. The identity's primary
    /// key (always derived here from the namespace and subject) decides
    /// concurrent links. The owner is read back rather than inferred from
    /// the insert, whose affected-row count for a no-op conflict differs
    /// between backends.
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn insert_identity(
        &self,
        txn: &DatabaseTransaction,
        link: &NewIdentity,
    ) -> Result<IdentityOwner, ExternalAuthStoreError> {
        let key = IdentityHash::of(&link.identity_namespace, &link.subject);
        identity::Entity::insert(identity::ActiveModel {
            identity_hash: Set(key.0.clone()),
            account: Set(link.account.0.clone()),
            provider_key: Set(link.provider_key.clone()),
            identity_namespace: Set(link.identity_namespace.clone()),
            subject: Set(link.subject.clone()),
            email_snapshot: Set(link.email_snapshot.clone()),
            display_name_snapshot: Set(link.display_name_snapshot.clone()),
            created_at: Set(micros(link.linked_at)),
            updated_at: Set(micros(link.linked_at)),
            last_login_at: Set(Some(micros(link.linked_at))),
        })
        .on_conflict_do_nothing_on([identity::Column::IdentityHash])
        .exec(txn)
        .await?;
        // A locking read sees the row another transaction committed even under
        // MySQL's repeatable read, where a plain read could use a snapshot
        // taken before it and miss the winner.
        let owner = identity::Entity::find_by_id(key.0)
            .one_for_update(txn)
            .await?
            .ok_or_else(|| {
                DbError::database_operation("external auth identity missing after insert")
            })?;
        Ok(if owner.account == link.account.0 {
            IdentityOwner::ThisAccount
        } else {
            IdentityOwner::OtherAccount
        })
    }

    /// Records a sign-in of the identity `linked` with the provider's current
    /// snapshots, only while it is still linked as read: to the same account
    /// and through the same provider. An unlink and relink committed since the
    /// read (to another account, or through another provider) is not touched.
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn touch_identity(
        &self,
        txn: &DatabaseTransaction,
        linked: &IdentityRecord,
        email_snapshot: Option<&str>,
        display_name_snapshot: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<IdentityTouch, ExternalAuthStoreError> {
        let now = micros(now);
        let touched = identity::Entity::update_many()
            .col_expr(
                identity::Column::EmailSnapshot,
                Expr::value(email_snapshot.map(str::to_string)),
            )
            .col_expr(
                identity::Column::DisplayNameSnapshot,
                Expr::value(display_name_snapshot.map(str::to_string)),
            )
            .col_expr(identity::Column::LastLoginAt, Expr::value(Some(now)))
            .col_expr(identity::Column::UpdatedAt, Expr::value(now))
            .filter(identity::Column::IdentityHash.eq(linked.identity.as_str()))
            .filter(identity::Column::Account.eq(linked.account.as_str()))
            .filter(identity::Column::ProviderKey.eq(linked.provider_key.as_str()))
            .exec(txn)
            .await?;
        Ok(if touched.rows_affected == 1 {
            IdentityTouch::Recorded
        } else {
            IdentityTouch::NoLongerLinked
        })
    }

    /// The identities linked to `account`, oldest first.
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn list_identities<C: ConnectionTrait>(
        &self,
        db: &C,
        account: &AccountKey,
    ) -> Result<Vec<IdentityRecord>, ExternalAuthStoreError> {
        Ok(identity::Entity::find()
            .filter(identity::Column::Account.eq(account.as_str()))
            .order_by_asc(identity::Column::CreatedAt)
            .order_by_asc(identity::Column::IdentityHash)
            .all(db)
            .await?
            .into_iter()
            .map(identity::Model::into_record)
            .collect())
    }

    /// Unlinks one identity of `account`; `false` when it is not this
    /// account's.
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn delete_identity<C: ConnectionTrait>(
        &self,
        db: &C,
        account: &AccountKey,
        identity: &IdentityHash,
    ) -> Result<bool, ExternalAuthStoreError> {
        Ok(identity::Entity::delete_many()
            .filter(identity::Column::Account.eq(account.as_str()))
            .filter(identity::Column::IdentityHash.eq(identity.as_str()))
            .exec(db)
            .await?
            .rows_affected
            == 1)
    }

    /// Unlinks every identity of `account` (on account deletion); returns how
    /// many.
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn delete_account_identities(
        &self,
        txn: &DatabaseTransaction,
        account: &AccountKey,
    ) -> Result<u64, ExternalAuthStoreError> {
        Ok(identity::Entity::delete_many()
            .filter(identity::Column::Account.eq(account.as_str()))
            .exec(txn)
            .await?
            .rows_affected)
    }

    /// Deletes login and pending flows that expired at or before `now`;
    /// returns how many.
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn delete_expired<C: ConnectionTrait>(
        &self,
        db: &C,
        now: DateTime<Utc>,
    ) -> Result<u64, ExternalAuthStoreError> {
        let now = micros(now);
        let logins = login::Entity::delete_many()
            .filter(login::Column::ExpiresAt.lte(now))
            .exec(db)
            .await?;
        let pendings = pending::Entity::delete_many()
            .filter(pending::Column::ExpiresAt.lte(now))
            .exec(db)
            .await?;
        Ok(logins.rows_affected + pendings.rows_affected)
    }
}

fn live_pending(
    flow: &FlowHash,
    browser: &BrowserBinding,
    now: DateTime<Utc>,
) -> sea_orm::Select<pending::Entity> {
    pending::Entity::find()
        .filter(pending::Column::FlowHash.eq(flow.as_str()))
        .filter(pending::Column::BrowserBindingHash.eq(browser.as_str()))
        .filter(pending::Column::ConsumedAt.is_null())
        .filter(pending::Column::ExpiresAt.gt(micros(now)))
}

fn micros(time: DateTime<Utc>) -> DateTime<Utc> {
    use chrono::SubsecRound as _;
    time.trunc_subsecs(6)
}

/// Test support: the entities' create statements, for the schema-equals-entity check in
/// `aster_forge_db_migration`. The entities themselves stay crate-private.
#[cfg(feature = "test-support")]
#[doc(hidden)]
#[must_use]
pub fn entity_create_statements(
    backend: sea_orm::DatabaseBackend,
) -> [(&'static str, sea_orm::sea_query::TableCreateStatement); 3] {
    let schema = sea_orm::Schema::new(backend);
    [
        (
            login_flows::TABLE,
            schema.create_table_from_entity(login::Entity),
        ),
        (
            pending_flows::TABLE,
            schema.create_table_from_entity(pending::Entity),
        ),
        (
            identities::TABLE,
            schema.create_table_from_entity(identity::Entity),
        ),
    ]
}

pub(crate) mod login {
    //! `SeaORM` entity of `aster_forge_external_auth_login_flows`: Forge-internal; products
    //! use the account-flow kernels.

    use sea_orm::entity::prelude::*;

    /// One started sign-in.
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_external_auth_login_flows")]
    pub struct Model {
        /// SHA-256 of the state.
        #[sea_orm(
            primary_key,
            auto_increment = false,
            column_type = "String(StringLen::N(64))"
        )]
        pub state_hash: String,
        /// SHA-256 of the binding secret.
        #[sea_orm(column_type = "String(StringLen::N(64))")]
        pub browser_binding_hash: String,
        /// Provider key.
        #[sea_orm(column_type = "String(StringLen::N(191))")]
        pub provider_key: String,
        /// OIDC nonce.
        #[sea_orm(column_type = "String(StringLen::N(512))", nullable)]
        pub nonce: Option<String>,
        /// PKCE verifier.
        #[sea_orm(column_type = "String(StringLen::N(512))", nullable)]
        pub pkce_verifier: Option<String>,
        /// Redirect URI.
        #[sea_orm(column_type = "String(StringLen::N(2048))")]
        pub redirect_uri: String,
        /// Return path.
        #[sea_orm(column_type = "String(StringLen::N(2048))")]
        pub return_path: String,
        /// Creation time.
        pub created_at: DateTimeUtc,
        /// Expiry.
        pub expires_at: DateTimeUtc,
        /// Consumption time.
        pub consumed_at: Option<DateTimeUtc>,
    }

    /// No relations.
    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}

    impl Model {
        pub(super) fn into_record(self) -> super::LoginFlowRecord {
            super::LoginFlowRecord {
                state: super::StateHash(self.state_hash),
                browser: super::BrowserBinding(self.browser_binding_hash),
                provider_key: self.provider_key,
                nonce: self.nonce,
                pkce_verifier: self.pkce_verifier,
                redirect_uri: self.redirect_uri,
                return_path: self.return_path,
                expires_at: self.expires_at,
            }
        }
    }
}

pub(crate) mod pending {
    //! `SeaORM` entity of `aster_forge_external_auth_pending_flows`: Forge-internal; products
    //! use the account-flow kernels.

    use sea_orm::entity::prelude::*;

    /// One pending flow.
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_external_auth_pending_flows")]
    pub struct Model {
        /// SHA-256 of the flow token.
        #[sea_orm(
            primary_key,
            auto_increment = false,
            column_type = "String(StringLen::N(64))"
        )]
        pub flow_hash: String,
        /// SHA-256 of the binding secret.
        #[sea_orm(column_type = "String(StringLen::N(64))")]
        pub browser_binding_hash: String,
        /// Provider key.
        #[sea_orm(column_type = "String(StringLen::N(191))")]
        pub provider_key: String,
        /// Identity namespace.
        #[sea_orm(column_type = "String(StringLen::N(512))")]
        pub identity_namespace: String,
        /// Identity subject.
        #[sea_orm(column_type = "String(StringLen::N(512))")]
        pub subject: String,
        /// Address an offer rests on.
        #[sea_orm(column_type = "String(StringLen::N(320))", nullable)]
        pub email: Option<String>,
        /// Account a link was offered to.
        #[sea_orm(column_type = "String(StringLen::N(191))", nullable)]
        pub link_account: Option<String>,
        /// Provider-verified address.
        #[sea_orm(column_type = "String(StringLen::N(320))", nullable)]
        pub provider_email: Option<String>,
        /// Provider display name.
        #[sea_orm(column_type = "String(StringLen::N(255))", nullable)]
        pub display_name: Option<String>,
        /// Provider preferred username.
        #[sea_orm(column_type = "String(StringLen::N(255))", nullable)]
        pub preferred_username: Option<String>,
        /// Return path.
        #[sea_orm(column_type = "String(StringLen::N(2048))")]
        pub return_path: String,
        /// Creation time.
        pub created_at: DateTimeUtc,
        /// Expiry.
        pub expires_at: DateTimeUtc,
        /// Consumption time.
        pub consumed_at: Option<DateTimeUtc>,
    }

    /// No relations.
    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}

    impl Model {
        pub(super) fn into_record(self) -> super::PendingFlowRecord {
            // Only Forge writes these rows, with an account key it validated.
            let offer = self.link_account.map(|account| super::LinkOffer {
                account: super::AccountKey(account),
                basis: self
                    .email
                    .map_or(super::LinkBasis::Password, super::LinkBasis::ConfirmedEmail),
            });
            super::PendingFlowRecord {
                flow: super::PendingFlow {
                    flow: super::FlowHash(self.flow_hash),
                    browser: super::BrowserBinding(self.browser_binding_hash),
                    provider_key: self.provider_key,
                    identity_namespace: self.identity_namespace,
                    subject: self.subject,
                    provider_email: self.provider_email,
                    display_name: self.display_name,
                    preferred_username: self.preferred_username,
                    return_path: self.return_path,
                    expires_at: self.expires_at,
                },
                offer,
            }
        }
    }
}

pub(crate) mod identity {
    //! `SeaORM` entity of `aster_forge_external_auth_identities`: Forge-internal; products use
    //! `ExternalAccountFlows` and the legacy importer.

    use sea_orm::entity::prelude::*;

    /// One linked identity.
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_external_auth_identities")]
    pub struct Model {
        /// Identity hash.
        #[sea_orm(
            primary_key,
            auto_increment = false,
            column_type = "String(StringLen::N(64))"
        )]
        pub identity_hash: String,
        /// Account key.
        #[sea_orm(column_type = "String(StringLen::N(191))")]
        pub account: String,
        /// Provider key.
        #[sea_orm(column_type = "String(StringLen::N(191))")]
        pub provider_key: String,
        /// Identity namespace.
        #[sea_orm(column_type = "String(StringLen::N(512))")]
        pub identity_namespace: String,
        /// Identity subject.
        #[sea_orm(column_type = "String(StringLen::N(512))")]
        pub subject: String,
        /// Email snapshot.
        #[sea_orm(column_type = "String(StringLen::N(320))", nullable)]
        pub email_snapshot: Option<String>,
        /// Display name snapshot.
        #[sea_orm(column_type = "String(StringLen::N(255))", nullable)]
        pub display_name_snapshot: Option<String>,
        /// Link time.
        pub created_at: DateTimeUtc,
        /// Update time.
        pub updated_at: DateTimeUtc,
        /// Last sign-in.
        pub last_login_at: Option<DateTimeUtc>,
    }

    /// No relations.
    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}

    impl Model {
        pub(super) fn into_record(self) -> super::IdentityRecord {
            super::IdentityRecord {
                identity: super::IdentityHash(self.identity_hash),
                account: super::AccountKey(self.account),
                provider_key: self.provider_key,
                identity_namespace: self.identity_namespace,
                subject: self.subject,
                email_snapshot: self.email_snapshot,
                display_name_snapshot: self.display_name_snapshot,
                created_at: self.created_at,
                last_login_at: self.last_login_at,
            }
        }
    }
}

#[cfg(test)]
mod tests;
