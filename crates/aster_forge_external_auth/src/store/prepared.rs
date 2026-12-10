//! The prepared sign-ins (K9, design §2.7): how an account prepared in advance is claimed. Read
//! and written only under the account's lock, at the `Flow` stage; the external-id key is unique,
//! so one id prepares one account.

use aster_forge_auth::{AccountId, AuthTxn};
use aster_forge_db::DbError;
use aster_forge_db::lock::{insert_locked, supports_row_locks};
use aster_forge_db::transaction::InTransaction;
use sea_orm::QuerySelect as _;
use sea_orm::sea_query::LockType;
use sea_orm::{
    ActiveValue::Set, ColumnTrait as _, ConnectionTrait, EntityTrait as _, QueryFilter as _,
};

use super::identifiers::ProviderId;
use super::{ExternalIdentityStore, prepared_sign_in};
use crate::flow::{ExternalId, IdKind};

const EXTERNAL_ID: &str = "external_id";
const AUTHORITATIVE_EMAIL: &str = "authoritative_email";

/// How a prepared account is claimed, as stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PreparedMethod {
    /// The immutable id at one issuer.
    ExternalId(ExternalId),
    /// The provider `provider`, authoritative for the address, with the issuer it had when the
    /// account was prepared: editing the provider row doesn't hand the account over.
    AuthoritativeEmail {
        provider: ProviderId,
        issuer: String,
    },
}

const fn kind_code(kind: IdKind) -> i16 {
    match kind {
        IdKind::OidcSub => 1,
        IdKind::GithubId => 2,
        IdKind::EntraOid => 3,
    }
}

const fn kind_of(code: i16) -> Option<IdKind> {
    match code {
        1 => Some(IdKind::OidcSub),
        2 => Some(IdKind::GithubId),
        3 => Some(IdKind::EntraOid),
        _ => None,
    }
}

impl ExternalIdentityStore {
    /// Writes `method` as the prepared sign-in of the account `txn` holds, replacing an earlier
    /// one. `false` (nothing written) when another account is prepared for the same external id.
    pub(crate) async fn prepare_in<S>(
        &self,
        txn: &AuthTxn<'_, S>,
        method: &PreparedMethod,
    ) -> Result<bool, DbError> {
        self.unprepare_in(txn).await?;
        let (name, provider, kind, issuer, id) = match method {
            PreparedMethod::ExternalId(id) => (
                EXTERNAL_ID,
                None,
                Some(kind_code(id.kind)),
                id.issuer.clone(),
                Some(id.id.clone()),
            ),
            PreparedMethod::AuthoritativeEmail { provider, issuer } => (
                AUTHORITATIVE_EMAIL,
                Some(provider.get()),
                None,
                issuer.clone(),
                None,
            ),
        };
        let row = prepared_sign_in::ActiveModel {
            account_id: Set(txn.account().get()),
            method: Set(name.to_owned()),
            provider_id: Set(provider),
            id_kind: Set(kind),
            identity_namespace: Set(issuer),
            external_id: Set(id),
        };
        let db = txn.transaction();
        if insert_locked(&db, row.clone())
            .await
            .map_err(DbError::from)?
            .is_some()
        {
            return Ok(true);
        }
        // The id is another account's preparation: stale when that account no longer awaits its
        // claim (a leftover), replaced then; a live one keeps it.
        let PreparedMethod::ExternalId(id) = method else {
            return Ok(false);
        };
        let Some(other) = self.prepared_for(&db, id).await? else {
            return Ok(false);
        };
        if other == txn.account()
            || super::identities::delete_stale(&db, other)
                .await
                .map_err(DbError::from)?
                == 0
        {
            return Ok(false);
        }
        Ok(insert_locked(&db, row)
            .await
            .map_err(DbError::from)?
            .is_some())
    }

    /// Deletes the prepared sign-in of the account `txn` holds, if it has one.
    pub(crate) async fn unprepare_in<S>(&self, txn: &AuthTxn<'_, S>) -> Result<(), DbError> {
        #[expect(
            clippy::disallowed_methods,
            reason = "pending #543 PR3: one prepared sign-in by its account"
        )]
        prepared_sign_in::Entity::delete_many()
            .filter(prepared_sign_in::Column::AccountId.eq(txn.account().get()))
            .exec(&txn.transaction())
            .await
            .map_err(DbError::from)?;
        Ok(())
    }

    /// The prepared sign-in of `account`, read on `conn` (under the account's lock in a claim):
    /// `None` when it has none, or a row of a shape this store does not write (fail closed).
    pub(crate) async fn prepared_of(
        &self,
        conn: &impl ConnectionTrait,
        account: AccountId,
    ) -> Result<Option<PreparedMethod>, DbError> {
        let row = prepared_sign_in::Entity::find_by_id(account.get())
            .one(conn)
            .await
            .map_err(DbError::from)?;
        Ok(row.and_then(method_of))
    }

    /// The account prepared for `id`, by a shared locking read in the transaction `conn` (where
    /// the backend has row locks): a preparation committed after the transaction's snapshot is
    /// seen (the claim locks the account and reads again).
    pub(crate) async fn prepared_for(
        &self,
        conn: &impl InTransaction,
        id: &ExternalId,
    ) -> Result<Option<AccountId>, DbError> {
        let mut select = prepared_sign_in::Entity::find()
            .filter(prepared_sign_in::Column::IdKind.eq(kind_code(id.kind)))
            .filter(prepared_sign_in::Column::IdentityNamespace.eq(id.issuer.as_str()))
            .filter(prepared_sign_in::Column::ExternalId.eq(id.id.as_str()));
        if supports_row_locks(conn.get_database_backend()) {
            select = select.lock(LockType::Share);
        }
        let row = select.one(conn).await.map_err(DbError::from)?;
        Ok(row.map(|row| AccountId::new(row.account_id)))
    }
}

/// The method of a stored row: exactly the shapes [`ExternalIdentityStore::prepare_in`] writes.
fn method_of(row: prepared_sign_in::Model) -> Option<PreparedMethod> {
    match (
        row.method.as_str(),
        row.provider_id,
        row.id_kind.and_then(kind_of),
        row.external_id,
    ) {
        (EXTERNAL_ID, None, Some(kind), Some(id)) if !id.is_empty() => {
            Some(PreparedMethod::ExternalId(ExternalId {
                kind,
                issuer: row.identity_namespace,
                id,
            }))
        }
        (AUTHORITATIVE_EMAIL, Some(provider), None, None) => {
            Some(PreparedMethod::AuthoritativeEmail {
                provider: ProviderId::new(provider),
                issuer: row.identity_namespace,
            })
        }
        _ => None,
    }
}
