//! Linking an identity and signing in through one: crate-private, for the sign-in kernel only
//! (linking never happens outside it).
#![cfg_attr(
    not(all(test, feature = "migrations")),
    expect(
        dead_code,
        reason = "the sign-in kernel calls these from P12/P13 on; TODO(P13): remove"
    )
)]

use aster_forge_auth::stage::Identity;
use aster_forge_auth::{AuthTxn, Clock};
use aster_forge_db::lock::LockingSelect as _;
use aster_forge_db::{DatabaseErrorKind, DbError};
use chrono::DateTime;
use sea_orm::sea_query::{Expr, OnConflict};
use sea_orm::{
    ColumnTrait as _, ConnectionTrait, DatabaseBackend, EntityTrait as _, NotSet, QueryFilter as _,
    Set, TryInsertResult,
};

use super::super::types::{IdentityNamespace, IdentitySubject, ProviderId};
use super::super::{
    ExternalAuthField, ExternalAuthStoreError, Result, check_text, database, identity, read_clock,
};
use super::{ExternalIdentity, ExternalIdentityStore};

/// The longest email or display name snapshot, in bytes.
pub(crate) const SNAPSHOT_MAX_BYTES: usize = 255;

/// What the provider reported about the identity, kept as a snapshot for the product's
/// linked-accounts page (never a live mapping).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ProfileSnapshot<'a> {
    /// The email the provider reported.
    pub(crate) email: Option<&'a str>,
    /// The display name the provider reported.
    pub(crate) display_name: Option<&'a str>,
}

impl ProfileSnapshot<'_> {
    fn check(&self) -> Result<()> {
        if let Some(email) = self.email {
            check_text(ExternalAuthField::Email, email, SNAPSHOT_MAX_BYTES, true)?;
        }
        if let Some(name) = self.display_name {
            check_text(
                ExternalAuthField::DisplayName,
                name,
                SNAPSHOT_MAX_BYTES,
                true,
            )?;
        }
        Ok(())
    }
}

/// The identity a link adds.
#[derive(Clone, Copy, Debug)]
pub(crate) struct NewIdentity<'a> {
    /// The provider it is linked through.
    pub(crate) provider: ProviderId,
    /// Who issues its subject.
    pub(crate) namespace: &'a IdentityNamespace,
    /// Its subject.
    pub(crate) subject: &'a IdentitySubject,
    /// What the provider reported.
    pub(crate) profile: ProfileSnapshot<'a>,
}

/// What [`ExternalIdentityStore::link_in`] did. Every outcome but `Linked` wrote nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use]
pub(crate) enum LinkOutcome {
    /// The identity is now linked to the account.
    Linked(ExternalIdentity),
    /// It already was, through the same provider.
    AlreadyThisAccount(ExternalIdentity),
    /// The identity (its namespace and subject, or its provider and subject) is linked elsewhere:
    /// to another account, or to this account through another provider.
    IdentityTaken,
    /// The account already has an identity of this provider.
    ProviderSlotTaken,
}

/// What [`ExternalIdentityStore::sign_in_in`] found under its lock.
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use]
pub(crate) enum SignIn {
    /// The identity is still linked as it was found; its last sign-in and snapshots are
    /// recorded. The product checks the account next.
    Recorded(ExternalIdentity),
    /// It is linked through another provider: this provider may not sign in as it. Nothing was
    /// written.
    ProviderMismatch,
    /// It is no longer linked as it was found (unlinked, or unlinked and linked again).
    /// Nothing was written.
    NotLinked,
}

impl ExternalIdentityStore {
    /// Links `new` to the account the transaction holds.
    ///
    /// One `INSERT … ON CONFLICT DO NOTHING` (`ON DUPLICATE KEY UPDATE id = id` on `MySQL`) on all
    /// three unique keys. When it inserted, the clock is read and the link time recorded; when a
    /// key was taken, each key is read back with a lock to name the owner (never inferred from
    /// affected-row counts, which differ by backend). A concurrent link of the same key waits for
    /// the other transaction and then finds its row.
    ///
    /// # Errors
    ///
    /// [`ExternalAuthStoreError::InvalidEntry`] for a snapshot over 255 bytes or with a control
    /// character (nothing written); [`ExternalAuthStoreError::Clock`];
    /// [`ExternalAuthStoreError::Database`], which is classified retryable when the row that took
    /// a key was gone by the read-back. Return it from the callback so the transaction rolls back.
    pub(crate) async fn link_in(
        &self,
        txn: &AuthTxn<'_, Identity>,
        clock: &dyn Clock,
        new: NewIdentity<'_>,
    ) -> Result<LinkOutcome> {
        new.profile.check()?;
        let account = txn.account().get();
        let db = txn.transaction();
        // Placeholder times, replaced after the clock is read below the row lock (D1).
        let row = identity::ActiveModel {
            id: NotSet,
            account_id: Set(account),
            provider_id: Set(new.provider.get()),
            identity_namespace: Set(new.namespace.as_str().to_owned()),
            subject: Set(new.subject.as_str().to_owned()),
            email_snapshot: Set(new.profile.email.map(str::to_owned)),
            display_name_snapshot: Set(new.profile.display_name.map(str::to_owned)),
            created_at: Set(DateTime::UNIX_EPOCH),
            updated_at: Set(DateTime::UNIX_EPOCH),
            last_login_at: Set(None),
        };
        // No conflict target: a taken key of any of the three unique indexes inserts nothing.
        let inserted = identity::Entity::insert(row)
            .on_conflict(
                OnConflict::new()
                    .do_nothing_on([identity::Column::Id])
                    .to_owned(),
            )
            .try_insert()
            .exec(db)
            .await
            .map_err(database)?;
        aster_forge_db::pause_point!("external_auth_identities.link.inserted");
        let TryInsertResult::Inserted(result) = inserted else {
            return taken(db, account, new).await;
        };
        let now = read_clock(clock)?;
        identity::Entity::update_many()
            .col_expr(identity::Column::CreatedAt, Expr::value(now))
            .col_expr(identity::Column::UpdatedAt, Expr::value(now))
            .col_expr(identity::Column::LastLoginAt, Expr::value(Some(now)))
            .filter(identity::Column::Id.eq(result.last_insert_id))
            .exec(db)
            .await
            .map_err(database)?;
        Ok(LinkOutcome::Linked(ExternalIdentity {
            id: super::IdentityId::new(result.last_insert_id),
            account: txn.account(),
            provider: new.provider,
            namespace: new.namespace.clone(),
            subject: new.subject.clone(),
            email_snapshot: new.profile.email.map(str::to_owned),
            display_name_snapshot: new.profile.display_name.map(str::to_owned),
            created_at: now,
            updated_at: now,
            last_login_at: Some(now),
        }))
    }

    /// Signs in through `found` (from [`ExternalIdentityStore::find`]) for the callback of
    /// `provider`: locks the identity's row by its id, checks it is still there and that
    /// `provider` is the one it was linked through (the provider fence), reads the clock and
    /// records the sign-in and the snapshots `profile` has (absent ones stay).
    ///
    /// # Errors
    ///
    /// [`ExternalAuthStoreError::InvalidEntry`] for a snapshot over 255 bytes or with a control
    /// character (nothing written); [`ExternalAuthStoreError::Clock`] and
    /// [`ExternalAuthStoreError::Database`].
    pub(crate) async fn sign_in_in<H>(
        &self,
        txn: &AuthTxn<'_, Identity, H>,
        clock: &dyn Clock,
        found: &ExternalIdentity,
        provider: ProviderId,
        profile: ProfileSnapshot<'_>,
    ) -> Result<SignIn> {
        profile.check()?;
        let db = txn.transaction();
        let by_id = identity::Column::Id.eq(found.id.get());
        if db.get_database_backend() == DatabaseBackend::Sqlite {
            // Write first, so the transaction holds `SQLite`'s write lock before it reads.
            identity::Entity::update_many()
                .col_expr(identity::Column::Id, Expr::col(identity::Column::Id))
                .filter(by_id.clone())
                .exec(db)
                .await
                .map_err(database)?;
        }
        let row = identity::Entity::find()
            .filter(by_id.clone())
            .one_for_update(db)
            .await
            .map_err(database)?;
        aster_forge_db::pause_point!("external_auth_identities.sign_in.locked");
        // Ids are never reused (sequences, `AUTOINCREMENT`; the legacy import moves the sequence
        // past the ids it keeps) and no write changes a row's account or key: the row with the
        // found id is the identity as found, or it is gone.
        let Some(row) = row else {
            return Ok(SignIn::NotLinked);
        };
        if row.provider_id != provider.get() {
            return Ok(SignIn::ProviderMismatch);
        }
        let now = read_clock(clock)?;
        let mut update = identity::Entity::update_many()
            .col_expr(identity::Column::LastLoginAt, Expr::value(Some(now)))
            .col_expr(identity::Column::UpdatedAt, Expr::value(now));
        let mut identity = ExternalIdentity::from(row);
        if let Some(email) = profile.email {
            update = update.col_expr(identity::Column::EmailSnapshot, Expr::value(email));
            identity.email_snapshot = Some(email.to_owned());
        }
        if let Some(name) = profile.display_name {
            update = update.col_expr(identity::Column::DisplayNameSnapshot, Expr::value(name));
            identity.display_name_snapshot = Some(name.to_owned());
        }
        update.filter(by_id).exec(db).await.map_err(database)?;
        identity.updated_at = now;
        identity.last_login_at = Some(now);
        Ok(SignIn::Recorded(identity))
    }
}

/// After an insert that wrote nothing: which key was taken, read back with a lock. Identity keys
/// first (namespace and subject, then provider and subject), then the account's provider slot.
async fn taken(
    db: &impl ConnectionTrait,
    account: i64,
    new: NewIdentity<'_>,
) -> Result<LinkOutcome> {
    let by_identity = identity::Entity::find()
        .filter(identity::Column::IdentityNamespace.eq(new.namespace.as_str()))
        .filter(identity::Column::Subject.eq(new.subject.as_str()))
        .one_for_update(db)
        .await
        .map_err(database)?;
    if let Some(row) = by_identity {
        return Ok(
            if row.account_id == account && row.provider_id == new.provider.get() {
                LinkOutcome::AlreadyThisAccount(ExternalIdentity::from(row))
            } else {
                LinkOutcome::IdentityTaken
            },
        );
    }
    let by_provider_subject = identity::Entity::find()
        .filter(identity::Column::ProviderId.eq(new.provider.get()))
        .filter(identity::Column::Subject.eq(new.subject.as_str()))
        .one_for_update(db)
        .await
        .map_err(database)?;
    if by_provider_subject.is_some() {
        return Ok(LinkOutcome::IdentityTaken);
    }
    let by_slot = identity::Entity::find()
        .filter(identity::Column::AccountId.eq(account))
        .filter(identity::Column::ProviderId.eq(new.provider.get()))
        .one_for_update(db)
        .await
        .map_err(database)?;
    if by_slot.is_some() {
        return Ok(LinkOutcome::ProviderSlotTaken);
    }
    // A key was taken when the insert ran and is free now: its row was deleted in between. The
    // transaction's retry links.
    Err(ExternalAuthStoreError::Database(
        DbError::database_operation_classified(
            "the external identity row holding a unique key disappeared",
            DatabaseErrorKind::SerializationFailure,
        ),
    ))
}
