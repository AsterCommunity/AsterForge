//! [`ExternalIdentityStore`]: reads of linked external identities (public), and the kernel's
//! link, sign-in and row delete (crate-private, in [`link`]); unlinking is public only through
//! `ExternalFlows::unlink_in` in `crate::external::sign_in`.

use crate::accounts::Held;
use crate::stage::Identity;
use crate::{AccountId, AuthTxn};

use aster_forge_api::{CursorPage, PageLimit};
use aster_forge_db::clock::Clock;
use aster_forge_db::lock::KeyOrdered;
use aster_forge_db::schema::{ForgeStore, TableSpec, Verified};
use aster_forge_db::transaction::{InTransaction, with_read_snapshot};
use aster_forge_utils::reverse_dns::ReverseDns;
use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait as _, Condition, DatabaseConnection, EntityTrait as _, PaginatorTrait as _,
    QueryFilter as _, QueryOrder as _, QuerySelect as _, UpdateMany,
};

use super::identifiers::{IdentityId, IdentityNamespace, IdentitySubject, ProviderId};
use super::{DOMAIN, Result, database, identity};

pub(crate) mod link;

/// The most identities one [`ExternalIdentityStore::list_for_account`] page holds.
pub const MAX_IDENTITY_PAGE: u64 = 100;

/// What [`ExternalFlows::unlink_in`](crate::external::sign_in::ExternalFlows::unlink_in) did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum Unlink {
    /// The identity was linked to the held account and is deleted.
    Unlinked,
    /// Nothing written: no identity with that id is linked to the held account (unknown,
    /// another account's, or already unlinked).
    NotLinked,
}

/// A linked external identity.
///
/// `Debug` shows whether the snapshots are present, not their values: they are personal data,
/// as is the subject (whose own `Debug` hides it).
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ExternalIdentity {
    /// Its id, for [`ExternalFlows::unlink_in`](crate::external::sign_in::ExternalFlows::unlink_in)
    /// and [`ExternalIdentityStore::find_for_account`].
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

/// The `aster_forge_external_auth_identities` table: which product account each external identity
/// (namespace and subject) is linked to, and through which provider (feature `store`).
///
/// An identity is unique by namespace and subject, by provider and subject, and an account has at
/// most one identity per provider. It signs in only through the provider it was linked through (the
/// provider fence): a second provider configured with the same issuer or origin cannot sign in as
/// it.
///
/// Products read an account's identities ([`Self::list_for_account`], [`Self::find`],
/// [`Self::find_for_account`]) and remove one through
/// [`ExternalFlows::unlink_in`](crate::external::sign_in::ExternalFlows::unlink_in) (a provider's
/// through `ExternalFlows::delete_provider_in`). Linking and signing in happen only through this
/// crate's sign-in kernel.
///
/// There are no foreign keys to the product's accounts or providers: when an account's
/// credentials go (a deletion, an unproven reset, an administrator's temporary password with
/// `OtherWaysIn::Remove`), Forge deletes its identities in that step,
/// before the product's `AccountHooks::remove_credentials_in`; a provider's when the product
/// deletes it through `ExternalFlows::delete_provider_in`, after its own provider row, in that
/// transaction, as its foreign-key cascades did. Login and pending
/// flows of a deleted provider stay until they expire; the kernel refuses every step of a flow
/// whose provider the product no longer resolves.
///
/// It is a `ForgeStore` of the external auth domain: built only from a `ForgeReady` whose verified
/// set contains its table (`aster_forge_auth::external::store::migrations()` extended). Every
/// `*_in` call must get its transaction from that same database: the writes go to the
/// transaction's database while the reads use the verified one.
///
/// Its writes take the `Identity` stage of the lock order, the last one, so nothing locks after
/// them: an unlink takes the account the product locked at any earlier stage (#704).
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
        vec![TableSpec::of::<identity::Entity>()]
    }

    fn assemble(proof: Verified<Self>, (): ()) -> Self {
        let (db, clock) = proof.into_parts();
        Self { db, clock }
    }
}

impl ExternalIdentityStore {
    /// Whether `account` has at least one linked external identity; read without a lock.
    ///
    /// # Errors
    ///
    /// [`aster_forge_db::DbError`].
    pub(crate) async fn any_for_account(
        &self,
        account: AccountId,
    ) -> std::result::Result<bool, aster_forge_db::DbError> {
        let row = identity::Entity::find()
            .filter(identity::Column::AccountId.eq(account.get()))
            .one(&self.db)
            .await
            .map_err(aster_forge_db::DbError::from)?;
        Ok(row.is_some())
    }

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
        let row = identity::Entity::find()
            .filter(identity::Column::IdentityNamespace.eq(namespace.as_str()))
            .filter(identity::Column::Subject.eq(subject.as_str()))
            .one(&self.db)
            .await
            .map_err(database)?;
        Ok(row.map(ExternalIdentity::from))
    }

    /// The identity `identity` if it is linked to `account`; read without a lock. `None` when
    /// no identity has that id or it is another account's.
    ///
    /// # Errors
    ///
    /// [`super::ExternalAuthStoreError::Database`].
    pub async fn find_for_account(
        &self,
        account: AccountId,
        identity: IdentityId,
    ) -> Result<Option<ExternalIdentity>> {
        let row = identity::Entity::find_by_id(identity.get())
            .filter(identity::Column::AccountId.eq(account.get()))
            .one(&self.db)
            .await
            .map_err(database)?;
        Ok(row.map(ExternalIdentity::from))
    }

    /// One page of the account's identities, oldest link first, and how many it has, read in one
    /// snapshot: `limit` per page (a larger one than [`MAX_IDENTITY_PAGE`] is cut to it),
    /// continuing strictly after `cursor` (the previous page's
    /// `next_cursor`). The total counts every identity of the account, whatever the cursor.
    /// Stable while identities are linked and unlinked: each identity appears on at most one page.
    ///
    /// # Errors
    ///
    /// [`super::ExternalAuthStoreError::Database`].
    pub async fn list_for_account(
        &self,
        account: AccountId,
        limit: PageLimit,
        cursor: Option<&IdentityCursor>,
    ) -> Result<CursorPage<ExternalIdentity, IdentityCursor>> {
        let limit = limit.at_most(MAX_IDENTITY_PAGE);
        let of_account =
            || identity::Entity::find().filter(identity::Column::AccountId.eq(account.get()));
        let mut page = of_account()
            .order_by_asc(identity::Column::CreatedAt)
            .order_by_asc(identity::Column::Id)
            .limit(limit.overfetch());
        if let Some(cursor) = cursor {
            page = page.filter(
                Condition::any()
                    .add(identity::Column::CreatedAt.gt(cursor.created_at))
                    .add(
                        Condition::all()
                            .add(identity::Column::CreatedAt.eq(cursor.created_at))
                            .add(identity::Column::Id.gt(cursor.id.get())),
                    ),
            );
        }
        let count = of_account();
        with_read_snapshot(&self.db, async |snapshot| {
            let total = count.count(snapshot).await.map_err(database)?;
            // Test hook: a link committed here must not reach the page read below.
            aster_forge_db::pause_point!("external_auth_identities.list.counted");
            let items = page
                .all(snapshot)
                .await
                .map_err(database)?
                .into_iter()
                .map(ExternalIdentity::from)
                .collect();
            Ok(CursorPage::from_overfetch(
                items,
                total,
                limit,
                ExternalIdentity::cursor,
            ))
        })
        .await
    }

    /// Unlinks the identity `identity` from the account `held` locks (as `lock_session` gives it:
    /// Forge moves to the identity stage itself). An identity of another account is left alone
    /// ([`Unlink::NotLinked`]). Whether the account keeps another way to sign in is the product's
    /// rule.
    ///
    /// # Errors
    ///
    /// [`super::ExternalAuthStoreError::Database`]; return it from the transaction
    /// callback so the transaction rolls back.
    pub(crate) async fn unlink_row_in(
        &self,
        held: &Held<'_, Identity>,
        identity: IdentityId,
    ) -> Result<Option<ExternalIdentity>> {
        let txn = held.auth();
        let row = identity::Entity::find_by_id(identity.get())
            .filter(identity::Column::AccountId.eq(txn.account().get()))
            .one(&txn.transaction())
            .await
            .map_err(database)?;
        let unlink = delete_linked(&txn.transaction(), identity, txn.account()).await?;
        aster_forge_db::pause_point!("external_auth_identities.unlink.deleted");
        aster_forge_logging::debug!(
            identity_id = identity.get(),
            account_id = txn.account().get(),
            outcome = match unlink {
                Unlink::Unlinked => "unlinked",
                Unlink::NotLinked => "not_linked",
            },
            "external identity unlink decided"
        );
        Ok(match unlink {
            Unlink::Unlinked => row.map(ExternalIdentity::from),
            Unlink::NotLinked => None,
        })
    }

    /// Deletes every identity linked through `provider`, after the product's provider row, for
    /// `ExternalFlows::delete_provider_in` (which keeps that order). Returns how many it deleted.
    pub(crate) async fn delete_for_provider_in<H: crate::stage::Holder>(
        &self,
        txn: &AuthTxn<'_, Identity, H>,
        provider: ProviderId,
    ) -> Result<u64> {
        KeyOrdered::rows(
            identity::Entity::find().filter(identity::Column::ProviderId.eq(provider.get())),
        )
        .delete(&txn.transaction())
        .await
        .map_err(database)
    }
}

/// Deletes every identity of the account `txn` holds, at the identity stage: Forge's part of an
/// account's credentials, which the account deletion, an unproven reset and an administrator's
/// temporary password with `OtherWaysIn::Remove` remove before the
/// product's `AccountHooks::remove_credentials_in` (O27). Pending sign-ins name no account:
/// nothing of them is the account's.
pub(crate) async fn delete_account_identities_in(
    txn: &AuthTxn<'_, Identity>,
) -> std::result::Result<u64, aster_forge_db::DbError> {
    KeyOrdered::rows(
        identity::Entity::find().filter(identity::Column::AccountId.eq(txn.account().get())),
    )
    .delete(&txn.transaction())
    .await
    .map_err(aster_forge_db::DbError::from)
}

/// Deletes the identity `identity` if it is linked to `account`, at the identity stage under the
/// account lock the caller holds.
async fn delete_linked(
    db: &impl InTransaction,
    identity: IdentityId,
    account: AccountId,
) -> Result<Unlink> {
    #[expect(
        clippy::disallowed_methods,
        reason = "#543 one-row exemption: one identity by its full primary key, fenced on its account, under the account lock the caller holds"
    )]
    let removed = identity::Entity::delete_many()
        .filter(identity::Column::Id.eq(identity.get()))
        .filter(identity::Column::AccountId.eq(account.get()))
        .exec(db)
        .await
        .map_err(database)?;
    Ok(if removed.rows_affected == 1 {
        Unlink::Unlinked
    } else {
        Unlink::NotLinked
    })
}

/// Writes the identity `identity` with what `set` adds, under the lock the caller took on its
/// row ([`link`]'s sign-in).
async fn update_locked(
    db: &impl InTransaction,
    identity: IdentityId,
    set: impl FnOnce(UpdateMany<identity::Entity>) -> UpdateMany<identity::Entity>,
) -> Result<()> {
    #[expect(
        clippy::disallowed_methods,
        reason = "#543 one-row exemption: one identity by its full primary key, under the row lock the caller holds"
    )]
    let update = identity::Entity::update_many();
    set(update)
        .filter(identity::Column::Id.eq(identity.get()))
        .exec(db)
        .await
        .map_err(database)?;
    Ok(())
}
