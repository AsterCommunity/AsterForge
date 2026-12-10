//! [`ExternalIdentityStore`]: reads and deletes of linked external identities (public), and the
//! kernel's link and sign-in (crate-private, in [`link`]).

use std::num::NonZeroU32;

use aster_forge_auth::stage::Identity;
use aster_forge_auth::{AccountId, AuthTxn};
use aster_forge_db::clock::Clock;
use aster_forge_db::schema::{ForgeStore, ReverseDns, TableSpec, Verified};
use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait as _, Condition, DatabaseConnection, EntityTrait as _, QueryFilter as _,
    QueryOrder as _, QuerySelect as _,
};

use super::identifiers::{IdentityId, IdentityNamespace, IdentitySubject, ProviderId};
use super::{DOMAIN, Result, database, identity, prepared_sign_in};

pub(crate) mod link;

/// The most identities one [`ExternalIdentityStore::list_for_account`] page holds.
pub const MAX_IDENTITY_PAGE: u32 = 100;

/// A linked external identity.
///
/// `Debug` shows whether the snapshots are present, not their values: they are personal data,
/// as is the subject (whose own `Debug` hides it).
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ExternalIdentity {
    /// Its id, for [`ExternalIdentityStore::unlink_in`].
    pub id: IdentityId,
    /// The product account it signs in to.
    pub account: AccountId,
    /// The provider it was linked through; the only one it signs in through.
    pub provider: ProviderId,
    /// Who issues its subject.
    pub namespace: IdentityNamespace,
    /// Its subject at the provider.
    pub subject: IdentitySubject,
    /// The email the provider reported at the last link or sign-in.
    pub email_snapshot: Option<String>,
    /// The display name the provider reported at the last link or sign-in.
    pub display_name_snapshot: Option<String>,
    /// When it was linked.
    pub created_at: DateTime<Utc>,
    /// When it last changed.
    pub updated_at: DateTime<Utc>,
    /// The last sign-in through it.
    pub last_login_at: Option<DateTime<Utc>>,
}

impl std::fmt::Debug for ExternalIdentity {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let presence = |value: &Option<String>| value.as_ref().map(|_| "<redacted>");
        formatter
            .debug_struct("ExternalIdentity")
            .field("id", &self.id)
            .field("account", &self.account)
            .field("provider", &self.provider)
            .field("namespace", &self.namespace)
            .field("subject", &self.subject)
            .field("email_snapshot", &presence(&self.email_snapshot))
            .field(
                "display_name_snapshot",
                &presence(&self.display_name_snapshot),
            )
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .field("last_login_at", &self.last_login_at)
            .finish()
    }
}

impl ExternalIdentity {
    /// Where the next page after this identity starts.
    #[must_use]
    pub const fn cursor(&self) -> IdentityCursor {
        IdentityCursor {
            created_at: self.created_at,
            id: self.id,
        }
    }
}

impl From<identity::Model> for ExternalIdentity {
    fn from(row: identity::Model) -> Self {
        Self {
            id: IdentityId::new(row.id),
            account: AccountId::new(row.account_id),
            provider: ProviderId::new(row.provider_id),
            namespace: IdentityNamespace::stored(row.identity_namespace),
            subject: IdentitySubject::stored(row.subject),
            email_snapshot: row.email_snapshot,
            display_name_snapshot: row.display_name_snapshot,
            created_at: row.created_at,
            updated_at: row.updated_at,
            last_login_at: row.last_login_at,
        }
    }
}

/// A position in an account's identities, ordered by link time then id: the last identity of the
/// previous page. Products may encode it in their own page tokens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdentityCursor {
    /// The link time of the last identity seen.
    pub created_at: DateTime<Utc>,
    /// Its id.
    pub id: IdentityId,
}

/// One page of an account's identities.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdentityPage {
    /// The identities, oldest link first.
    pub items: Vec<ExternalIdentity>,
    /// Where the next page starts; `None` on the last page.
    pub next: Option<IdentityCursor>,
}

/// The `aster_forge_external_auth_identities` table: which product account each external identity
/// (namespace and subject) is linked to, and through which provider (feature `store`).
///
/// An identity is unique by namespace and subject, by provider and subject, and an account has at
/// most one identity per provider. It signs in only through the provider it was linked through (the
/// provider fence): a second provider configured with the same issuer or origin cannot sign in as
/// it.
///
/// Products read an account's identities ([`Self::list_for_account`], [`Self::find`]) and delete
/// them ([`Self::unlink_in`], [`Self::delete_account_in`], [`Self::delete_for_provider_in`]).
/// Linking and signing in happen only through this crate's sign-in kernel.
///
/// There are no foreign keys to the product's accounts or providers: when the product deletes an
/// account it calls [`Self::delete_account_in`], and when it deletes a provider
/// [`Self::delete_for_provider_in`], in the transaction that deletes the product row, as its
/// foreign-key cascades did. Login and pending flows of a deleted provider stay until they expire;
/// the kernel refuses every step of a flow whose provider the product no longer resolves.
///
/// It is a `ForgeStore` of the external auth domain: built only from a `ForgeReady` whose verified
/// set contains its table (`aster_forge_external_auth::store::migrations()` extended). Every `*_in` call
/// must get an [`AuthTxn`] from a transaction on that same database: the writes go to the
/// transaction's database while the reads use the verified one.
///
/// Its writes take the `Identity` stage of the lock order, the last one, so nothing locks after
/// them; earlier stages don't compile:
///
/// ```compile_fail,E0308
/// # use aster_forge_auth::{AuthTxn, stage::Flow};
/// # use aster_forge_external_auth::store::{ExternalIdentityStore, IdentityId};
/// # async fn wrong_stage(store: &ExternalIdentityStore, flow: AuthTxn<'_, Flow>) {
/// let _ = store.unlink_in(&flow, IdentityId::new(1)).await;
/// # }
/// ```
///
/// An unlink or an account deletion needs the account held, so it is the account the
/// product locked:
///
/// ```compile_fail,E0308
/// # use aster_forge_auth::{AuthTxn, stage::{Identity, NoAccount}};
/// # use aster_forge_external_auth::store::ExternalIdentityStore;
/// # async fn anonymous(store: &ExternalIdentityStore, identity: AuthTxn<'_, Identity, NoAccount>) {
/// let _ = store.delete_account_in(&identity).await;
/// # }
/// ```
#[derive(Clone)]
pub struct ExternalIdentityStore {
    db: DatabaseConnection,
    /// Read only after a lock, by the kernel's link and sign-in ([`link`]).
    clock: Clock,
}

impl std::fmt::Debug for ExternalIdentityStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExternalIdentityStore")
            .finish_non_exhaustive()
    }
}

impl ForgeStore for ExternalIdentityStore {
    const DOMAIN: ReverseDns = DOMAIN;
    type Config = ();

    fn tables() -> Vec<TableSpec> {
        vec![
            TableSpec::of::<identity::Entity>(),
            TableSpec::of::<prepared_sign_in::Entity>(),
        ]
    }

    fn assemble(proof: Verified<Self>, (): ()) -> Self {
        let (db, clock) = proof.into_parts();
        Self { db, clock }
    }
}

impl ExternalIdentityStore {
    /// The identity with `namespace` and `subject`, if one is linked; read without a lock.
    ///
    /// # Errors
    ///
    /// [`super::ExternalAuthStoreError::Database`].
    pub async fn find(
        &self,
        namespace: &IdentityNamespace,
        subject: &IdentitySubject,
    ) -> Result<Option<ExternalIdentity>> {
        self.find_on(&self.db, namespace, subject).await
    }

    /// As [`Self::find`], on `conn` (a transaction's own connection).
    pub(crate) async fn find_on(
        &self,
        conn: &impl sea_orm::ConnectionTrait,
        namespace: &IdentityNamespace,
        subject: &IdentitySubject,
    ) -> Result<Option<ExternalIdentity>> {
        let row = identity::Entity::find()
            .filter(identity::Column::IdentityNamespace.eq(namespace.as_str()))
            .filter(identity::Column::Subject.eq(subject.as_str()))
            .one(conn)
            .await
            .map_err(database)?;
        Ok(row.map(ExternalIdentity::from))
    }

    #[cfg(feature = "flows")]
    /// As [`Self::find`], by a shared locking read in the transaction `conn` (where the backend
    /// has row locks): it sees a link committed after the transaction's snapshot.
    pub(crate) async fn find_shared_in(
        &self,
        conn: &impl aster_forge_db::transaction::InTransaction,
        namespace: &IdentityNamespace,
        subject: &IdentitySubject,
    ) -> Result<Option<ExternalIdentity>> {
        let mut select = identity::Entity::find()
            .filter(identity::Column::IdentityNamespace.eq(namespace.as_str()))
            .filter(identity::Column::Subject.eq(subject.as_str()));
        if aster_forge_db::lock::supports_row_locks(conn.get_database_backend()) {
            select = select.lock(sea_orm::sea_query::LockType::Share);
        }
        let row = select.one(conn).await.map_err(database)?;
        Ok(row.map(ExternalIdentity::from))
    }

    /// The account's identities, oldest link first, at most `limit` per page (clamped to
    /// [`MAX_IDENTITY_PAGE`]), starting after `after`. Stable while identities are linked and
    /// unlinked: each identity appears on at most one page.
    ///
    /// # Errors
    ///
    /// [`super::ExternalAuthStoreError::Database`].
    pub async fn list_for_account(
        &self,
        account: AccountId,
        after: Option<IdentityCursor>,
        limit: NonZeroU32,
    ) -> Result<IdentityPage> {
        let limit = limit.get().min(MAX_IDENTITY_PAGE);
        let mut query = identity::Entity::find()
            .filter(identity::Column::AccountId.eq(account.get()))
            .order_by_asc(identity::Column::CreatedAt)
            .order_by_asc(identity::Column::Id)
            .limit(u64::from(limit) + 1);
        if let Some(after) = after {
            query = query.filter(
                Condition::any()
                    .add(identity::Column::CreatedAt.gt(after.created_at))
                    .add(
                        Condition::all()
                            .add(identity::Column::CreatedAt.eq(after.created_at))
                            .add(identity::Column::Id.gt(after.id.get())),
                    ),
            );
        }
        let mut items: Vec<ExternalIdentity> = query
            .all(&self.db)
            .await
            .map_err(database)?
            .into_iter()
            .map(ExternalIdentity::from)
            .collect();
        let more = items.len() > limit as usize;
        items.truncate(limit as usize);
        let next = if more {
            items.last().map(ExternalIdentity::cursor)
        } else {
            None
        };
        Ok(IdentityPage { items, next })
    }

    /// Unlinks the identity `identity` from the account the transaction holds. Returns whether
    /// it was linked to that account; an identity of another account is left alone. Whether
    /// the account keeps another way to sign in is the product's rule.
    ///
    /// # Errors
    ///
    /// [`super::ExternalAuthStoreError::Database`]; return it from the transaction
    /// callback so the transaction rolls back.
    pub async fn unlink_in(
        &self,
        txn: &AuthTxn<'_, Identity>,
        identity: IdentityId,
    ) -> Result<bool> {
        #[expect(
            clippy::disallowed_methods,
            reason = "pending #543 PR3: one identity by id and account"
        )]
        let removed = identity::Entity::delete_many()
            .filter(identity::Column::Id.eq(identity.get()))
            .filter(identity::Column::AccountId.eq(txn.account().get()))
            .exec(&txn.transaction())
            .await
            .map_err(database)?;
        aster_forge_db::pause_point!("external_auth_identities.unlink.deleted");
        let unlinked = removed.rows_affected == 1;
        aster_forge_logging::debug!(
            identity_id = identity.get(),
            account_id = txn.account().get(),
            outcome = if unlinked { "unlinked" } else { "not_linked" },
            "external identity unlink decided"
        );
        Ok(unlinked)
    }

    /// Deletes every identity of the account the transaction holds, for the product's account
    /// deletion, in its transaction. Returns how many it deleted. (Pending sign-ins name no
    /// account: nothing of them is the account's.)
    ///
    /// # Errors
    ///
    /// [`super::ExternalAuthStoreError::Database`]; return it from the callback.
    pub async fn delete_account_in(&self, txn: &AuthTxn<'_, Identity>) -> Result<u64> {
        // Defence in depth: the account's preparation once it no longer awaits its claim (the
        // flows' steps remove it already). A reset of the sign-in, which calls this through
        // `remove_credentials_in`, keeps the preparation it just wrote: the account awaits.
        delete_stale(&txn.transaction(), txn.account())
            .await
            .map_err(database)?;
        #[expect(
            clippy::disallowed_methods,
            reason = "pending #543 PR3: several rows: an account's identities"
        )]
        let removed = identity::Entity::delete_many()
            .filter(identity::Column::AccountId.eq(txn.account().get()))
            .exec(&txn.transaction())
            .await
            .map_err(database)?;
        Ok(removed.rows_affected)
    }

    /// Deletes every identity linked through `provider`, for the product's provider deletion,
    /// in its transaction (which holds no account). Returns how many it deleted.
    ///
    /// # Errors
    ///
    /// [`super::ExternalAuthStoreError::Database`]; return it from the callback.
    pub async fn delete_for_provider_in<H>(
        &self,
        txn: &AuthTxn<'_, Identity, H>,
        provider: ProviderId,
    ) -> Result<u64> {
        #[expect(
            clippy::disallowed_methods,
            reason = "pending #543 PR3: several rows: a provider's identities"
        )]
        let removed = identity::Entity::delete_many()
            .filter(identity::Column::ProviderId.eq(provider.get()))
            .exec(&txn.transaction())
            .await
            .map_err(database)?;
        Ok(removed.rows_affected)
    }
}

/// Deletes the preparation of `account` when the account no longer awaits its claim (a later
/// standing, or deleted): a leftover. How many rows it deleted (0 or 1).
pub(crate) async fn delete_stale(
    conn: &impl sea_orm::ConnectionTrait,
    account: AccountId,
) -> std::result::Result<u64, sea_orm::DbErr> {
    let backend = sea_orm::ConnectionTrait::get_database_backend(conn);
    let (first, second) = match backend {
        sea_orm::DbBackend::Postgres => ("$1", "$2"),
        _ => ("?", "?"),
    };
    let sql = format!(
        "DELETE FROM {prepared} WHERE account_id = {first} AND NOT EXISTS (SELECT 1 FROM \
         {accounts} WHERE id = {second} AND email_standing = 'awaiting_claim' AND deleted_at IS \
         NULL)",
        prepared = sea_orm::EntityName::table_name(&prepared_sign_in::Entity),
        accounts = aster_forge_auth::ACCOUNTS_TABLE,
    );
    let removed = sea_orm::ConnectionTrait::execute_raw(
        conn,
        sea_orm::Statement::from_sql_and_values(
            backend,
            sql,
            [account.get().into(), account.get().into()],
        ),
    )
    .await?;
    Ok(removed.rows_affected())
}
