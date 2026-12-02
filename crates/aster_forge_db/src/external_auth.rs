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

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, Utc};
use sea_orm::sea_query::{
    Alias, ColumnDef, Expr, Index, IndexCreateStatement, Table, TableCreateStatement,
};
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DatabaseBackend, EntityTrait, QueryFilter, QueryOrder,
    Set,
};

use crate::DbError;
use crate::lock::LockingSelect;

/// Login flow table name.
#[doc(hidden)]
pub const EXTERNAL_AUTH_LOGIN_FLOWS_TABLE: &str = "aster_forge_external_auth_login_flows";
/// Pending flow table name.
#[doc(hidden)]
pub const EXTERNAL_AUTH_PENDING_FLOWS_TABLE: &str = "aster_forge_external_auth_pending_flows";
/// Identity table name.
#[doc(hidden)]
pub const EXTERNAL_AUTH_IDENTITIES_TABLE: &str = "aster_forge_external_auth_identities";
/// Index on `aster_forge_external_auth_login_flows.expires_at`.
#[doc(hidden)]
pub const EXTERNAL_AUTH_LOGIN_FLOWS_EXPIRES_AT_INDEX: &str =
    "idx_aster_forge_external_auth_login_flows_expires_at";
/// Index on `aster_forge_external_auth_pending_flows.expires_at`.
#[doc(hidden)]
pub const EXTERNAL_AUTH_PENDING_FLOWS_EXPIRES_AT_INDEX: &str =
    "idx_aster_forge_external_auth_pending_flows_expires_at";
/// Index on `aster_forge_external_auth_identities.account`.
#[doc(hidden)]
pub const EXTERNAL_AUTH_IDENTITIES_ACCOUNT_INDEX: &str =
    "idx_aster_forge_external_auth_identities_account";

/// Name of the Forge migration that creates `aster_forge_external_auth_login_flows`.
pub const FORGE_EXTERNAL_AUTH_LOGIN_FLOWS_MIGRATION: &str =
    "forge_m20261202_000302_external_auth_login_flows";
/// Name of the Forge migration that creates `aster_forge_external_auth_pending_flows`.
pub const FORGE_EXTERNAL_AUTH_PENDING_FLOWS_MIGRATION: &str =
    "forge_m20261202_000303_external_auth_pending_flows";
/// Name of the Forge migration that creates `aster_forge_external_auth_identities`.
pub const FORGE_EXTERNAL_AUTH_IDENTITIES_MIGRATION: &str =
    "forge_m20261202_000304_external_auth_identities";

const LOGIN_FLOW_COLUMNS: &[&str] = &[
    "state_hash",
    "browser_binding_hash",
    "provider_key",
    "nonce",
    "pkce_verifier",
    "redirect_uri",
    "return_path",
    "created_at",
    "expires_at",
    "consumed_at",
];
const PENDING_FLOW_COLUMNS: &[&str] = &[
    "flow_hash",
    "browser_binding_hash",
    "provider_key",
    "identity_namespace",
    "subject",
    "email",
    "link_account",
    "provider_email",
    "display_name",
    "preferred_username",
    "return_path",
    "created_at",
    "expires_at",
    "consumed_at",
];
const IDENTITY_COLUMNS: &[&str] = &[
    "identity_hash",
    "account",
    "provider_key",
    "identity_namespace",
    "subject",
    "email_snapshot",
    "display_name_snapshot",
    "created_at",
    "updated_at",
    "last_login_at",
];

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
    /// The identity was unlinked or relinked since it was read; the sign-in
    /// must not proceed for that account.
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
    /// The database lacks a Forge-owned external-auth table or column.
    #[error(
        "external auth schema is missing {missing}; register \
         aster_forge_db_migration::forge_migrations() in the product Migrator and run \
         migration `{migration}`"
    )]
    SchemaOutdated {
        /// What is missing, such as ``table `aster_forge_external_auth_identities` ``.
        missing: String,
        /// Name of the Forge migration that provides it.
        migration: &'static str,
    },
    /// A database operation failed.
    #[error(transparent)]
    Database(#[from] DbError),
}

impl From<sea_orm::DbErr> for ExternalAuthStoreError {
    fn from(error: sea_orm::DbErr) -> Self {
        Self::Database(DbError::from(error))
    }
}

/// Rows of the external-auth tables. Stateless apart from remembering a
/// successful schema check; share clones. Use one store per database: the
/// remembered check is not keyed by connection.
#[derive(Clone, Default, Debug)]
pub struct ExternalAuthFlowStore {
    schema_verified: Arc<AtomicBool>,
}

impl ExternalAuthFlowStore {
    /// A store whose schema has not been checked yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Checks that the three tables exist.
    ///
    /// # Errors
    ///
    /// Returns [`ExternalAuthStoreError::SchemaOutdated`] naming the missing
    /// migration, or a database error.
    pub async fn verify_schema<C: ConnectionTrait>(
        &self,
        db: &C,
    ) -> Result<(), ExternalAuthStoreError> {
        if self.schema_verified.load(Ordering::Acquire) {
            return Ok(());
        }
        for (table, migration, columns, key) in [
            (
                EXTERNAL_AUTH_LOGIN_FLOWS_TABLE,
                FORGE_EXTERNAL_AUTH_LOGIN_FLOWS_MIGRATION,
                LOGIN_FLOW_COLUMNS,
                "state_hash",
            ),
            (
                EXTERNAL_AUTH_PENDING_FLOWS_TABLE,
                FORGE_EXTERNAL_AUTH_PENDING_FLOWS_MIGRATION,
                PENDING_FLOW_COLUMNS,
                "flow_hash",
            ),
            (
                EXTERNAL_AUTH_IDENTITIES_TABLE,
                FORGE_EXTERNAL_AUTH_IDENTITIES_MIGRATION,
                IDENTITY_COLUMNS,
                "identity_hash",
            ),
        ] {
            let missing = crate::schema_check::missing_columns(db, table, columns).await?;
            if missing.len() == columns.len() {
                return Err(ExternalAuthStoreError::SchemaOutdated {
                    missing: format!("table `{table}`"),
                    migration,
                });
            }
            if let Some(column) = missing.first() {
                return Err(ExternalAuthStoreError::SchemaOutdated {
                    missing: format!("column `{table}.{column}`"),
                    migration,
                });
            }
            if !crate::schema_check::has_primary_key(db, table, &[key]).await? {
                return Err(ExternalAuthStoreError::SchemaOutdated {
                    missing: format!("primary key `{table}({key})`"),
                    migration,
                });
            }
        }
        self.schema_verified.store(true, Ordering::Release);
        Ok(())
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
        self.verify_schema(db).await?;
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
    pub async fn consume_login_flow<C: ConnectionTrait>(
        &self,
        db: &C,
        state: &StateHash,
        browser: &BrowserBinding,
        now: DateTime<Utc>,
    ) -> Result<Option<LoginFlowRecord>, ExternalAuthStoreError> {
        self.verify_schema(db).await?;
        let now = micros(now);
        let live = || {
            Condition::all()
                .add(login::Column::StateHash.eq(state.as_str()))
                .add(login::Column::BrowserBindingHash.eq(browser.as_str()))
                .add(login::Column::ConsumedAt.is_null())
                .add(login::Column::ExpiresAt.gt(now))
        };
        let Some(row) = login::Entity::find().filter(live()).one(db).await? else {
            return Ok(None);
        };
        crate::pause_point!("external_auth.consume_login.after_read");
        let consumed = login::Entity::update_many()
            .col_expr(login::Column::ConsumedAt, Expr::value(Some(now)))
            .filter(live())
            .exec(db)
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
        self.verify_schema(db).await?;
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
        self.verify_schema(db).await?;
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
    pub async fn lock_pending_flow<C: ConnectionTrait>(
        &self,
        db: &C,
        flow: &FlowHash,
        browser: &BrowserBinding,
        now: DateTime<Utc>,
    ) -> Result<Option<PendingFlowRecord>, ExternalAuthStoreError> {
        self.verify_schema(db).await?;
        Ok(live_pending(flow, browser, now)
            .one_for_update(db)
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
    pub async fn offer_link<C: ConnectionTrait>(
        &self,
        db: &C,
        flow: &FlowHash,
        offer: &LinkOffer,
        now: DateTime<Utc>,
    ) -> Result<OfferOutcome, ExternalAuthStoreError> {
        self.verify_schema(db).await?;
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
            .exec(db)
            .await?;
        // A locking read, like `insert_identity`'s: it sees a consumption
        // another transaction committed in between, even under MySQL's
        // repeatable read, and holds the row until the caller's transaction
        // ends.
        let standing = pending::Entity::find()
            .filter(live())
            .one_for_update(db)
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
    pub async fn consume_pending_flow<C: ConnectionTrait>(
        &self,
        db: &C,
        flow: &FlowHash,
        now: DateTime<Utc>,
    ) -> Result<bool, ExternalAuthStoreError> {
        self.verify_schema(db).await?;
        let now = micros(now);
        let consumed = pending::Entity::update_many()
            .col_expr(pending::Column::ConsumedAt, Expr::value(Some(now)))
            .filter(pending::Column::FlowHash.eq(flow.as_str()))
            .filter(pending::Column::ConsumedAt.is_null())
            .filter(pending::Column::ExpiresAt.gt(now))
            .exec(db)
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
        self.verify_schema(db).await?;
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
    pub async fn insert_identity<C: ConnectionTrait>(
        &self,
        db: &C,
        link: &NewIdentity,
    ) -> Result<IdentityOwner, ExternalAuthStoreError> {
        self.verify_schema(db).await?;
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
        .exec(db)
        .await?;
        // A locking read sees the row another transaction committed even under
        // MySQL's repeatable read, where a plain read could use a snapshot
        // taken before it and miss the winner.
        let owner = identity::Entity::find_by_id(key.0)
            .one_for_update(db)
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

    /// Records a sign-in of `identity` for `account` with the provider's
    /// current snapshots, only while the identity is still linked to that
    /// account.
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn touch_identity<C: ConnectionTrait>(
        &self,
        db: &C,
        identity: &IdentityHash,
        account: &AccountKey,
        email_snapshot: Option<&str>,
        display_name_snapshot: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<IdentityTouch, ExternalAuthStoreError> {
        self.verify_schema(db).await?;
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
            .filter(identity::Column::IdentityHash.eq(identity.as_str()))
            .filter(identity::Column::Account.eq(account.as_str()))
            .exec(db)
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
        self.verify_schema(db).await?;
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
        self.verify_schema(db).await?;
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
    pub async fn delete_account_identities<C: ConnectionTrait>(
        &self,
        db: &C,
        account: &AccountKey,
    ) -> Result<u64, ExternalAuthStoreError> {
        self.verify_schema(db).await?;
        Ok(identity::Entity::delete_many()
            .filter(identity::Column::Account.eq(account.as_str()))
            .exec(db)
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
        self.verify_schema(db).await?;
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

fn utc(backend: DatabaseBackend, column: &str) -> ColumnDef {
    let mut definition = ColumnDef::new(Alias::new(column));
    match backend {
        DatabaseBackend::MySql => {
            definition.custom(Alias::new("datetime(6)"));
        }
        _ => {
            definition.timestamp_with_time_zone();
        }
    }
    definition
}

fn text(column: &str, len: u32) -> ColumnDef {
    let mut definition = ColumnDef::new(Alias::new(column));
    definition.string_len(len);
    definition
}

/// A key column compared byte for byte (`utf8mb4_bin` on `MySQL`). Its PAD
/// SPACE rule ignores trailing spaces, so writers reject keys with
/// surrounding whitespace (the kernel validates account keys).
fn key(backend: DatabaseBackend, column: &str, len: u32) -> ColumnDef {
    let mut definition = ColumnDef::new(Alias::new(column));
    match backend {
        DatabaseBackend::MySql => {
            definition.custom(Alias::new(format!(
                "varchar({len}) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin"
            )));
        }
        _ => {
            definition.string_len(len);
        }
    }
    definition
}

/// Builds `aster_forge_external_auth_login_flows`.
#[doc(hidden)]
#[must_use]
pub fn create_external_auth_login_flows_table(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(EXTERNAL_AUTH_LOGIN_FLOWS_TABLE))
        .if_not_exists()
        .col(text("state_hash", 64).not_null().primary_key())
        .col(text("browser_binding_hash", 64).not_null())
        .col(key(backend, "provider_key", 191).not_null())
        .col(text("nonce", 512).null())
        .col(text("pkce_verifier", 512).null())
        .col(text("redirect_uri", 2048).not_null())
        .col(text("return_path", 2048).not_null())
        .col(utc(backend, "created_at").not_null())
        .col(utc(backend, "expires_at").not_null())
        .col(utc(backend, "consumed_at").null())
        .to_owned()
}

/// Builds the index on `aster_forge_external_auth_login_flows.expires_at`.
#[doc(hidden)]
#[must_use]
pub fn create_external_auth_login_flows_expires_at_index() -> IndexCreateStatement {
    Index::create()
        .name(EXTERNAL_AUTH_LOGIN_FLOWS_EXPIRES_AT_INDEX)
        .table(Alias::new(EXTERNAL_AUTH_LOGIN_FLOWS_TABLE))
        .col(Alias::new("expires_at"))
        .if_not_exists()
        .to_owned()
}

/// Builds `aster_forge_external_auth_pending_flows`.
#[doc(hidden)]
#[must_use]
pub fn create_external_auth_pending_flows_table(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(EXTERNAL_AUTH_PENDING_FLOWS_TABLE))
        .if_not_exists()
        .col(text("flow_hash", 64).not_null().primary_key())
        .col(text("browser_binding_hash", 64).not_null())
        .col(key(backend, "provider_key", 191).not_null())
        .col(text("identity_namespace", 512).not_null())
        .col(text("subject", 512).not_null())
        .col(text("email", 320).null())
        .col(key(backend, "link_account", 191).null())
        .col(text("provider_email", 320).null())
        .col(text("display_name", 255).null())
        .col(text("preferred_username", 255).null())
        .col(text("return_path", 2048).not_null())
        .col(utc(backend, "created_at").not_null())
        .col(utc(backend, "expires_at").not_null())
        .col(utc(backend, "consumed_at").null())
        .to_owned()
}

/// Builds the index on `aster_forge_external_auth_pending_flows.expires_at`.
#[doc(hidden)]
#[must_use]
pub fn create_external_auth_pending_flows_expires_at_index() -> IndexCreateStatement {
    Index::create()
        .name(EXTERNAL_AUTH_PENDING_FLOWS_EXPIRES_AT_INDEX)
        .table(Alias::new(EXTERNAL_AUTH_PENDING_FLOWS_TABLE))
        .col(Alias::new("expires_at"))
        .if_not_exists()
        .to_owned()
}

/// Builds `aster_forge_external_auth_identities`.
#[doc(hidden)]
#[must_use]
pub fn create_external_auth_identities_table(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(EXTERNAL_AUTH_IDENTITIES_TABLE))
        .if_not_exists()
        .col(text("identity_hash", 64).not_null().primary_key())
        .col(key(backend, "account", 191).not_null())
        .col(key(backend, "provider_key", 191).not_null())
        .col(text("identity_namespace", 512).not_null())
        .col(text("subject", 512).not_null())
        .col(text("email_snapshot", 320).null())
        .col(text("display_name_snapshot", 255).null())
        .col(utc(backend, "created_at").not_null())
        .col(utc(backend, "updated_at").not_null())
        .col(utc(backend, "last_login_at").null())
        .to_owned()
}

/// Builds the index on `aster_forge_external_auth_identities.account`.
#[doc(hidden)]
#[must_use]
pub fn create_external_auth_identities_account_index() -> IndexCreateStatement {
    Index::create()
        .name(EXTERNAL_AUTH_IDENTITIES_ACCOUNT_INDEX)
        .table(Alias::new(EXTERNAL_AUTH_IDENTITIES_TABLE))
        .col(Alias::new("account"))
        .if_not_exists()
        .to_owned()
}

mod login {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_external_auth_login_flows")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub state_hash: String,
        pub browser_binding_hash: String,
        pub provider_key: String,
        pub nonce: Option<String>,
        pub pkce_verifier: Option<String>,
        pub redirect_uri: String,
        pub return_path: String,
        pub created_at: DateTimeUtc,
        pub expires_at: DateTimeUtc,
        pub consumed_at: Option<DateTimeUtc>,
    }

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

mod pending {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_external_auth_pending_flows")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub flow_hash: String,
        pub browser_binding_hash: String,
        pub provider_key: String,
        pub identity_namespace: String,
        pub subject: String,
        pub email: Option<String>,
        pub link_account: Option<String>,
        pub provider_email: Option<String>,
        pub display_name: Option<String>,
        pub preferred_username: Option<String>,
        pub return_path: String,
        pub created_at: DateTimeUtc,
        pub expires_at: DateTimeUtc,
        pub consumed_at: Option<DateTimeUtc>,
    }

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

mod identity {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_external_auth_identities")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub identity_hash: String,
        pub account: String,
        pub provider_key: String,
        pub identity_namespace: String,
        pub subject: String,
        pub email_snapshot: Option<String>,
        pub display_name_snapshot: Option<String>,
        pub created_at: DateTimeUtc,
        pub updated_at: DateTimeUtc,
        pub last_login_at: Option<DateTimeUtc>,
    }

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
