//! Persistence of external sign-in flows and linked identities.
//!
//! Three Forge-owned tables back the external-auth account-flow kernel
//! (`aster_forge_auth_account`):
//!
//! - `external_auth_login_flows`: one row per started sign-in, keyed by the
//!   hash of the OAuth `state`, bound to the starting browser by the hash of a
//!   binding secret, single use.
//! - `external_auth_pending_flows`: a sign-in that could not finish at the
//!   callback (email verification, password link, or a link that must wait for
//!   the account's full authentication), keyed by the hash of a flow token.
//! - `external_auth_identities`: the link between a provider identity
//!   (namespace and subject) and an account, keyed by the hash of the pair so
//!   one identity links to at most one account.
//!
//! Only hashes of `state`, binding secrets and flow tokens are stored. Every
//! operation runs on the caller's connection, so it joins the caller's
//! transaction. The kernel owns the semantics; this module owns the rows.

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
pub const EXTERNAL_AUTH_LOGIN_FLOWS_TABLE: &str = "external_auth_login_flows";
/// Pending flow table name.
pub const EXTERNAL_AUTH_PENDING_FLOWS_TABLE: &str = "external_auth_pending_flows";
/// Identity table name.
pub const EXTERNAL_AUTH_IDENTITIES_TABLE: &str = "external_auth_identities";
/// Index on `external_auth_login_flows.expires_at`.
pub const EXTERNAL_AUTH_LOGIN_FLOWS_EXPIRES_AT_INDEX: &str =
    "idx_external_auth_login_flows_expires_at";
/// Index on `external_auth_pending_flows.expires_at`.
pub const EXTERNAL_AUTH_PENDING_FLOWS_EXPIRES_AT_INDEX: &str =
    "idx_external_auth_pending_flows_expires_at";
/// Index on `external_auth_identities.account`.
pub const EXTERNAL_AUTH_IDENTITIES_ACCOUNT_INDEX: &str = "idx_external_auth_identities_account";

/// Name of the Forge migration that creates `external_auth_login_flows`.
pub const FORGE_EXTERNAL_AUTH_LOGIN_FLOWS_MIGRATION: &str =
    "forge_m20261202_000302_external_auth_login_flows";
/// Name of the Forge migration that creates `external_auth_pending_flows`.
pub const FORGE_EXTERNAL_AUTH_PENDING_FLOWS_MIGRATION: &str =
    "forge_m20261202_000303_external_auth_pending_flows";
/// Name of the Forge migration that creates `external_auth_identities`.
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

/// Rejects account keys the stores cannot compare byte for byte on every
/// backend.
fn checked_account(account: &str) -> Result<&str, ExternalAuthStoreError> {
    if account.is_empty()
        || account.len() > 191
        || account.trim() != account
        || account.chars().any(char::is_control)
    {
        return Err(ExternalAuthStoreError::InvalidAccount);
    }
    Ok(account)
}

/// Longest stored redirect URI or return path, in bytes.
pub const MAX_EXTERNAL_AUTH_URL_LEN: usize = 2048;
/// Longest stored identity namespace or subject, in bytes.
pub const MAX_EXTERNAL_AUTH_IDENTITY_PART_LEN: usize = 512;

/// A started sign-in, as stored.
#[derive(Clone, PartialEq, Eq)]
pub struct LoginFlowRecord {
    /// SHA-256 of the OAuth `state`.
    pub state_hash: String,
    /// SHA-256 of the browser binding secret.
    pub browser_binding_hash: String,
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
/// account's full authentication, as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingFlowRecord {
    /// SHA-256 of the flow token.
    pub flow_hash: String,
    /// SHA-256 of the browser binding secret.
    pub browser_binding_hash: String,
    /// The provider of the identity.
    pub provider_key: String,
    /// The identity's namespace (issuer).
    pub identity_namespace: String,
    /// The identity's subject.
    pub subject: String,
    /// A confirmed address the link is tied to (provider-verified, or
    /// verified by mail); the completing account must still own it.
    pub email: Option<String>,
    /// The account a pending link was offered to; only that account may
    /// complete it.
    pub link_account: Option<String>,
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

/// A linked identity, as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentityRecord {
    /// The identity's stable id ([`identity_hash`]); derived from the
    /// namespace and subject when stored, whatever the caller sets.
    pub identity_hash: String,
    /// The account it links to (the product's id as a string).
    pub account: String,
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

/// The stable id of an identity: SHA-256 of the namespace's byte length, a
/// colon, the namespace and the subject. The length prefix keeps every
/// (namespace, subject) pair distinct, whatever characters either contains.
#[must_use]
pub fn identity_hash(identity_namespace: &str, subject: &str) -> String {
    aster_forge_crypto::sha256_hex(
        format!("{}:{identity_namespace}{subject}", identity_namespace.len()).as_bytes(),
    )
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
        /// What is missing, such as ``table `external_auth_identities` ``.
        missing: String,
        /// Name of the Forge migration that provides it.
        migration: &'static str,
    },
    /// An account key was empty, longer than 191 bytes, or had surrounding
    /// whitespace or control characters (`MySQL`'s binary collation ignores
    /// trailing spaces, so such keys could match another account's rows).
    #[error("invalid external auth account key")]
    InvalidAccount,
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
            state_hash: Set(flow.state_hash),
            browser_binding_hash: Set(flow.browser_binding_hash),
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

    /// Consumes the live sign-in of `state_hash` started by the browser with
    /// `browser_binding_hash`. `None` when unknown, bound to another browser,
    /// expired (`now >= expires_at`) or already consumed; of concurrent
    /// callbacks exactly one gets `Some`.
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn consume_login_flow<C: ConnectionTrait>(
        &self,
        db: &C,
        state_hash: &str,
        browser_binding_hash: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<LoginFlowRecord>, ExternalAuthStoreError> {
        self.verify_schema(db).await?;
        let now = micros(now);
        let live = || {
            login::Entity::find()
                .filter(login::Column::StateHash.eq(state_hash))
                .filter(login::Column::BrowserBindingHash.eq(browser_binding_hash))
                .filter(login::Column::ConsumedAt.is_null())
                .filter(login::Column::ExpiresAt.gt(now))
        };
        let Some(row) = live().one(db).await? else {
            return Ok(None);
        };
        crate::pause_point!("external_auth.consume_login.after_read");
        let consumed = login::Entity::update_many()
            .col_expr(login::Column::ConsumedAt, Expr::value(Some(now)))
            .filter(login::Column::StateHash.eq(state_hash))
            .filter(login::Column::BrowserBindingHash.eq(browser_binding_hash))
            .filter(login::Column::ConsumedAt.is_null())
            .filter(login::Column::ExpiresAt.gt(now))
            .exec(db)
            .await?;
        Ok((consumed.rows_affected == 1).then(|| row.into_record()))
    }

    /// Stores a pending flow.
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn insert_pending_flow<C: ConnectionTrait>(
        &self,
        db: &C,
        flow: PendingFlowRecord,
        now: DateTime<Utc>,
    ) -> Result<(), ExternalAuthStoreError> {
        self.verify_schema(db).await?;
        pending::Entity::insert(pending::ActiveModel {
            flow_hash: Set(flow.flow_hash),
            browser_binding_hash: Set(flow.browser_binding_hash),
            provider_key: Set(flow.provider_key),
            identity_namespace: Set(flow.identity_namespace),
            subject: Set(flow.subject),
            email: Set(flow.email),
            link_account: Set(flow.link_account),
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

    /// The live pending flow of `flow_hash` bound to `browser_binding_hash`,
    /// locked when `db` is a write transaction (`FOR UPDATE`).
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn find_pending_flow<C: ConnectionTrait>(
        &self,
        db: &C,
        flow_hash: &str,
        browser_binding_hash: &str,
        now: DateTime<Utc>,
        lock: bool,
    ) -> Result<Option<PendingFlowRecord>, ExternalAuthStoreError> {
        self.verify_schema(db).await?;
        let query = pending::Entity::find()
            .filter(pending::Column::FlowHash.eq(flow_hash))
            .filter(pending::Column::BrowserBindingHash.eq(browser_binding_hash))
            .filter(pending::Column::ConsumedAt.is_null())
            .filter(pending::Column::ExpiresAt.gt(micros(now)));
        let row = if lock {
            query.one_for_update(db).await?
        } else {
            query.one(db).await?
        };
        Ok(row.map(pending::Model::into_record))
    }

    /// Offers a live pending flow's link to `account`, tied to the confirmed
    /// address `email` when the offer rests on one (`None` for a password
    /// link). A later offer replaces an earlier one. Returns whether the
    /// offer stands afterwards: `false` when the flow was consumed or expired
    /// meanwhile. The result is read back, so it does not depend on how a
    /// backend counts unchanged rows.
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn set_pending_link<C: ConnectionTrait>(
        &self,
        db: &C,
        flow_hash: &str,
        account: &str,
        email: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<bool, ExternalAuthStoreError> {
        self.verify_schema(db).await?;
        let account = checked_account(account)?;
        let now = micros(now);
        let live = || {
            Condition::all()
                .add(pending::Column::FlowHash.eq(flow_hash))
                .add(pending::Column::ConsumedAt.is_null())
                .add(pending::Column::ExpiresAt.gt(now))
        };
        pending::Entity::update_many()
            .col_expr(
                pending::Column::LinkAccount,
                Expr::value(Some(account.to_string())),
            )
            .col_expr(
                pending::Column::Email,
                Expr::value(email.map(str::to_string)),
            )
            .filter(live())
            .exec(db)
            .await?;
        let offered = pending::Entity::find().filter(live()).one(db).await?;
        Ok(offered.is_some_and(|flow| {
            flow.link_account.as_deref() == Some(account) && flow.email.as_deref() == email
        }))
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
        flow_hash: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, ExternalAuthStoreError> {
        self.verify_schema(db).await?;
        let now = micros(now);
        let consumed = pending::Entity::update_many()
            .col_expr(pending::Column::ConsumedAt, Expr::value(Some(now)))
            .filter(pending::Column::FlowHash.eq(flow_hash))
            .filter(pending::Column::ConsumedAt.is_null())
            .filter(pending::Column::ExpiresAt.gt(now))
            .exec(db)
            .await?;
        Ok(consumed.rows_affected == 1)
    }

    /// The identity of `namespace` and `subject`, if linked.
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
            identity::Entity::find_by_id(identity_hash(identity_namespace, subject))
                .one(db)
                .await?
                .map(identity::Model::into_record),
        )
    }

    /// Links an identity to an account unless the identity is already
    /// linked, and returns the account the identity is linked to afterwards:
    /// `record.account` when this call (or an earlier one for the same
    /// account) linked it, another account when that one holds it. The
    /// identity's primary key decides concurrent links. The owner is read
    /// back rather than inferred from the insert, whose affected-row count
    /// for a no-op conflict differs between backends.
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn insert_identity<C: ConnectionTrait>(
        &self,
        db: &C,
        record: &IdentityRecord,
    ) -> Result<String, ExternalAuthStoreError> {
        self.verify_schema(db).await?;
        let account = checked_account(&record.account)?;
        // The key is always derived here, so no caller can store one
        // identity under two keys.
        let key = identity_hash(&record.identity_namespace, &record.subject);
        identity::Entity::insert(identity::ActiveModel {
            identity_hash: Set(key.clone()),
            account: Set(account.to_string()),
            provider_key: Set(record.provider_key.clone()),
            identity_namespace: Set(record.identity_namespace.clone()),
            subject: Set(record.subject.clone()),
            email_snapshot: Set(record.email_snapshot.clone()),
            display_name_snapshot: Set(record.display_name_snapshot.clone()),
            created_at: Set(micros(record.created_at)),
            updated_at: Set(micros(record.created_at)),
            last_login_at: Set(record.last_login_at.map(micros)),
        })
        .on_conflict_do_nothing_on([identity::Column::IdentityHash])
        .exec(db)
        .await?;
        // A locking read sees the row another transaction committed even under
        // MySQL's repeatable read, where a plain read could use a snapshot
        // taken before it and miss the winner.
        identity::Entity::find_by_id(key)
            .one_for_update(db)
            .await?
            .map(|row| row.account)
            .ok_or_else(|| {
                DbError::database_operation("external auth identity missing after insert").into()
            })
    }

    /// Records a sign-in of the identity linked to `account` with the
    /// provider's current snapshots; `false` when the identity is no longer
    /// linked to that account (unlinked or relinked since it was read), in
    /// which case the sign-in must not proceed for `account`.
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn touch_identity<C: ConnectionTrait>(
        &self,
        db: &C,
        identity_hash: &str,
        account: &str,
        email_snapshot: Option<&str>,
        display_name_snapshot: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<bool, ExternalAuthStoreError> {
        self.verify_schema(db).await?;
        let account = checked_account(account)?;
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
            .filter(identity::Column::IdentityHash.eq(identity_hash))
            .filter(identity::Column::Account.eq(account))
            .exec(db)
            .await?;
        Ok(touched.rows_affected == 1)
    }

    /// The identities linked to `account`, oldest first.
    ///
    /// # Errors
    ///
    /// Returns a schema or database error.
    pub async fn list_identities<C: ConnectionTrait>(
        &self,
        db: &C,
        account: &str,
    ) -> Result<Vec<IdentityRecord>, ExternalAuthStoreError> {
        self.verify_schema(db).await?;
        let account = checked_account(account)?;
        Ok(identity::Entity::find()
            .filter(identity::Column::Account.eq(account))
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
        account: &str,
        identity_hash: &str,
    ) -> Result<bool, ExternalAuthStoreError> {
        self.verify_schema(db).await?;
        let account = checked_account(account)?;
        Ok(identity::Entity::delete_many()
            .filter(identity::Column::Account.eq(account))
            .filter(identity::Column::IdentityHash.eq(identity_hash))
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
        account: &str,
    ) -> Result<u64, ExternalAuthStoreError> {
        self.verify_schema(db).await?;
        let account = checked_account(account)?;
        Ok(identity::Entity::delete_many()
            .filter(identity::Column::Account.eq(account))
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

/// Builds `external_auth_login_flows`.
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

/// Builds the index on `external_auth_login_flows.expires_at`.
#[must_use]
pub fn create_external_auth_login_flows_expires_at_index() -> IndexCreateStatement {
    Index::create()
        .name(EXTERNAL_AUTH_LOGIN_FLOWS_EXPIRES_AT_INDEX)
        .table(Alias::new(EXTERNAL_AUTH_LOGIN_FLOWS_TABLE))
        .col(Alias::new("expires_at"))
        .if_not_exists()
        .to_owned()
}

/// Builds `external_auth_pending_flows`.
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

/// Builds the index on `external_auth_pending_flows.expires_at`.
#[must_use]
pub fn create_external_auth_pending_flows_expires_at_index() -> IndexCreateStatement {
    Index::create()
        .name(EXTERNAL_AUTH_PENDING_FLOWS_EXPIRES_AT_INDEX)
        .table(Alias::new(EXTERNAL_AUTH_PENDING_FLOWS_TABLE))
        .col(Alias::new("expires_at"))
        .if_not_exists()
        .to_owned()
}

/// Builds `external_auth_identities`.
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

/// Builds the index on `external_auth_identities.account`.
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
    #[sea_orm(table_name = "external_auth_login_flows")]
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
                state_hash: self.state_hash,
                browser_binding_hash: self.browser_binding_hash,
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
    #[sea_orm(table_name = "external_auth_pending_flows")]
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
            super::PendingFlowRecord {
                flow_hash: self.flow_hash,
                browser_binding_hash: self.browser_binding_hash,
                provider_key: self.provider_key,
                identity_namespace: self.identity_namespace,
                subject: self.subject,
                email: self.email,
                link_account: self.link_account,
                provider_email: self.provider_email,
                display_name: self.display_name,
                preferred_username: self.preferred_username,
                return_path: self.return_path,
                expires_at: self.expires_at,
            }
        }
    }
}

mod identity {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "external_auth_identities")]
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
                identity_hash: self.identity_hash,
                account: self.account,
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
