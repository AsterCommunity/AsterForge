//! Every statement on `aster_forge_auth_invitations` (#683): the invitations an administrator
//! issued, their end, and an administrator's list. The account flows decide every write through
//! the invitation lifecycle ([`lifecycle::invitation`](super::lifecycle::invitation)); the
//! statements here write only what it decided.
//!
//! Each invitation is a row; its link is a verification token of the account flows (subject
//! `invitation:<id>`), mailed only to the invited address. An invitation's row keeps its address
//! while it is pending, expired or revoked; once accepted it keeps the account it created
//! instead, and no address: the account has the address, and a later deletion of the account
//! leaves none behind here.
//!
//! Locks: an invitation's row is locked at the token stage of the lock order (account → flow →
//! mfa → cooldown → token → identity), before its link's token row: the issue after the
//! address's allowance (whose slots serialize two issues to one address), the revocation first,
//! and the acceptance after the account it creates.

use aster_forge_db::clock::WaitBound;
use aster_forge_db::schema::TableSpec;
use aster_forge_db::transaction::with_read_snapshot;
use chrono::{DateTime, Utc};
use sea_orm::{ColumnTrait as _, Condition, EntityTrait as _, PaginatorTrait as _};
use sea_orm::{QueryFilter as _, QueryOrder as _, QuerySelect as _};

#[cfg(feature = "flows")]
use aster_forge_db::lock::LockingSelect as _;
#[cfg(feature = "flows")]
use aster_forge_db::transaction::InTransaction;
#[cfg(feature = "flows")]
use aster_forge_validation::email::NormalizedEmail;
#[cfg(feature = "flows")]
use sea_orm::ConnectionTrait;
#[cfg(feature = "flows")]
use sea_orm::Set;
#[cfg(feature = "flows")]
use sea_orm::sea_query::Expr;

use super::AccountStore;
use super::error::{AccountStoreError, Result};
use super::lifecycle::invitation::{Ended, State};
use super::list::PAGE_LIMIT_MAX;
use crate::AccountId;

mod entity;

use entity::{Column, Entity, Model};

/// The stored status of a pending invitation (pending and expired alike: an expiry is judged).
const PENDING: &str = "pending";
/// The stored status of an accepted invitation.
const ACCEPTED: &str = "accepted";
/// The stored status of a revoked or superseded invitation.
const REVOKED: &str = "revoked";

/// The invitation table, for the accounts domain's verified set.
pub(super) fn tables() -> Vec<TableSpec> {
    vec![TableSpec::of::<Entity>()]
}

/// The invitation table as the migrated schema has it, for the accounts domain's schema test.
#[cfg(all(test, feature = "migrations"))]
pub(super) fn entity_table() -> aster_forge_db_migration::testing::EntityTable {
    use super::migrations::names;
    aster_forge_db_migration::testing::EntityTable::of::<Entity>()
        .index(
            names::INVITATIONS_EMAIL_INDEX,
            &[names::INVITATION_EMAIL, names::INVITATION_STATUS],
        )
        .index(
            names::INVITATIONS_ISSUED_INDEX,
            &[names::INVITATION_ISSUED_AT, names::INVITATION_ID],
        )
        .binary_key(names::INVITATION_EMAIL)
        .binary_key(names::INVITATION_STATUS)
}

/// An invitation's id: what an administrator revokes it by.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InvitationId(i64);

impl InvitationId {
    /// The invitation with the id `id`, as the product got it from [`Invitation::id`].
    #[must_use]
    pub const fn new(id: i64) -> Self {
        Self(id)
    }

    /// The id.
    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }
}

impl std::fmt::Display for InvitationId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

/// An invitation, with its state judged when it was read. `Debug` hides the address.
#[derive(Clone, PartialEq, Eq)]
pub struct Invitation {
    id: InvitationId,
    email: Option<String>,
    state: State,
    issued_by: Option<AccountId>,
    accepted_account: Option<AccountId>,
    issued_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
    ended_at: Option<DateTime<Utc>>,
}

impl Invitation {
    /// Its id.
    #[must_use]
    pub const fn id(&self) -> InvitationId {
        self.id
    }

    /// The invited address, normalized; `None` once accepted (the account it created has it:
    /// [`Self::accepted_account`]).
    #[must_use]
    pub fn email(&self) -> Option<&str> {
        self.email.as_deref()
    }

    /// Its state when it was read: pending, expired, accepted or revoked (never
    /// [`State::Absent`]).
    #[must_use]
    pub const fn state(&self) -> State {
        self.state
    }

    /// The account that issued it; `None` for the server's command line.
    #[must_use]
    pub const fn issued_by(&self) -> Option<AccountId> {
        self.issued_by
    }

    /// The account its acceptance created.
    #[must_use]
    pub const fn accepted_account(&self) -> Option<AccountId> {
        self.accepted_account
    }

    /// When it was issued.
    #[must_use]
    pub const fn issued_at(&self) -> DateTime<Utc> {
        self.issued_at
    }

    /// When its link stops working.
    #[must_use]
    pub const fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }

    /// When it was accepted or revoked; `None` while pending or expired.
    #[must_use]
    pub const fn ended_at(&self) -> Option<DateTime<Utc>> {
        self.ended_at
    }

    /// `row`, its state judged at `now`.
    fn of(row: Model, now: DateTime<Utc>) -> Result<Self> {
        let id = InvitationId(row.id);
        let ended = match row.status.as_str() {
            PENDING => None,
            ACCEPTED => Some(Ended::Accepted),
            REVOKED => Some(Ended::Revoked),
            _ => {
                return Err(AccountStoreError::CorruptInvitation {
                    invitation: id,
                    column: "status",
                });
            }
        };
        Ok(Self {
            id,
            email: row.email,
            state: State::of(ended, row.expires_at, now),
            issued_by: row.issued_by.map(AccountId::new),
            accepted_account: row.accepted_account_id.map(AccountId::new),
            issued_at: row.issued_at,
            expires_at: row.expires_at,
            ended_at: row.ended_at,
        })
    }
}

impl std::fmt::Debug for Invitation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Invitation")
            .field("id", &self.id)
            .field("state", &self.state)
            .field("issued_by", &self.issued_by)
            .field("accepted_account", &self.accepted_account)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// A position in the list of invitations, newest first: the next page holds the invitations
/// issued strictly before `issued_at`, or then with a smaller id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvitationCursor {
    /// When the last invitation of the previous page was issued.
    pub issued_at: DateTime<Utc>,
    /// Its id.
    pub id: InvitationId,
}

/// A page of [`AccountStore::invitation_page`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvitationPage {
    /// The invitations, newest first, each judged when the page was read.
    pub items: Vec<Invitation>,
    /// Every invitation, read in the same snapshot as `items`; the cursor does not change it.
    pub total: u64,
    /// Where the next page starts; `None` on the last page.
    pub next_cursor: Option<InvitationCursor>,
}

/// An invitation read under its row's lock, with the clock read after the lock: what a flow
/// asks the invitation lifecycle about, and the time its write records.
#[cfg(feature = "flows")]
#[derive(Debug)]
pub(crate) struct LockedInvitation {
    pub(crate) invitation: Invitation,
    pub(crate) locked_at: DateTime<Utc>,
}

impl AccountStore {
    /// The invitations, newest first, and how many there are, read in one snapshot: an
    /// administrator's list. `limit` below 1 is 1, above
    /// [`PAGE_LIMIT_MAX`](super::PAGE_LIMIT_MAX) is that maximum; `cursor` is the previous page's
    /// [`InvitationPage::next_cursor`]. Each is judged as the page is read (a pending one past its
    /// expiry is [`State::Expired`]).
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::CorruptInvitation`] for a row the store never wrote,
    /// [`AccountStoreError::Clock`] and [`AccountStoreError::Database`].
    pub async fn invitation_page(
        &self,
        limit: u64,
        cursor: Option<&InvitationCursor>,
    ) -> Result<InvitationPage> {
        let limit = limit.clamp(1, PAGE_LIMIT_MAX);
        let mut query = Entity::find();
        if let Some(cursor) = cursor {
            query = query.filter(
                Condition::any()
                    .add(Column::IssuedAt.lt(cursor.issued_at))
                    .add(
                        Condition::all()
                            .add(Column::IssuedAt.eq(cursor.issued_at))
                            .add(Column::Id.lt(cursor.id.get())),
                    ),
            );
        }
        let page = query
            .order_by_desc(Column::IssuedAt)
            .order_by_desc(Column::Id)
            .limit(limit.saturating_add(1));
        let (total, mut rows) = with_read_snapshot(
            self.connection(),
            async |snapshot| -> Result<(u64, Vec<Model>)> {
                let total = Entity::find().count(snapshot).await?;
                Ok((total, page.all(snapshot).await?))
            },
        )
        .await?;
        let has_more = u64::try_from(rows.len()).unwrap_or(u64::MAX) > limit;
        rows.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        let next_cursor = rows
            .last()
            .filter(|_| has_more)
            .map(|last| InvitationCursor {
                issued_at: last.issued_at,
                id: InvitationId(last.id),
            });
        let now = self.unlocked_now()?;
        let items = rows
            .into_iter()
            .map(|row| Invitation::of(row, now))
            .collect::<Result<_>>()?;
        Ok(InvitationPage {
            items,
            total,
            next_cursor,
        })
    }

    /// The invitation `id`, by a plain read on `conn`, judged now: what the invitee's page shows
    /// before the form, and an acceptance's check before its first lock.
    #[cfg(feature = "flows")]
    pub(crate) async fn find_invitation(
        &self,
        conn: &impl ConnectionTrait,
        id: InvitationId,
    ) -> Result<Option<Invitation>> {
        let row = Entity::find_by_id(id.get()).one(conn).await?;
        let now = self.unlocked_now()?;
        row.map(|row| Invitation::of(row, now)).transpose()
    }

    /// Locks the invitation `id` and reads the clock after the lock; `None` when there is none.
    #[cfg(feature = "flows")]
    pub(crate) async fn lock_invitation_in(
        &self,
        txn: &impl InTransaction,
        id: InvitationId,
    ) -> Result<Option<LockedInvitation>> {
        let Some(locked) = Entity::find_by_id(id.get())
            .one_for_update(txn)
            .await?
            .into_option()
        else {
            return Ok(None);
        };
        let locked_at = self
            .clock()
            .now(&locked)
            .map_err(AccountStoreError::Clock)?;
        Ok(Some(LockedInvitation {
            invitation: Invitation::of(locked.into_row(), locked_at)?,
            locked_at,
        }))
    }

    /// The ids of the invitations of `email` still stored as pending (expired ones too), in id
    /// order, by a plain read: the issue locks each by its primary key afterwards
    /// ([`Self::lock_invitation_in`]) and judges it under that lock. A plain read, not a locking
    /// one: a locking read that matches nothing locks the index gap on `MySQL`, where the issue's
    /// insert then meets another issue's. The issue makes the read after the address's allowance
    /// (a locking read), so on `MySQL` its snapshot begins after an issue to the same address that
    /// held the allowance committed.
    #[cfg(feature = "flows")]
    pub(crate) async fn pending_invitation_ids(
        &self,
        conn: &impl ConnectionTrait,
        email: &NormalizedEmail,
    ) -> Result<Vec<InvitationId>> {
        Ok(Entity::find()
            .select_only()
            .column(Column::Id)
            .filter(Column::Email.eq(email.as_str()))
            .filter(Column::Status.eq(PENDING))
            .order_by_asc(Column::Id)
            .into_tuple::<i64>()
            .all(conn)
            .await?
            .into_iter()
            .map(InvitationId)
            .collect())
    }

    /// Inserts a pending invitation of `email`, issued by `issued_by`, its times read from the
    /// clock after the insert: issued now, expiring `ttl` later.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::AfterInsert`] once the row was written (return it, so the transaction
    /// rolls back), [`AccountStoreError::GeneratedKeyTaken`] when the generated id was taken (a
    /// lagging sequence), and [`AccountStoreError::Database`].
    #[cfg(feature = "flows")]
    pub(crate) async fn insert_invitation_in(
        &self,
        txn: &impl InTransaction,
        email: &NormalizedEmail,
        issued_by: Option<AccountId>,
        ttl: chrono::TimeDelta,
    ) -> Result<LockedInvitation> {
        let row = entity::ActiveModel {
            email: Set(Some(email.as_str().to_owned())),
            status: Set(PENDING.to_owned()),
            issued_by: Set(issued_by.map(AccountId::get)),
            accepted_account_id: Set(None),
            issued_at: Set(DateTime::UNIX_EPOCH),
            expires_at: Set(DateTime::UNIX_EPOCH),
            ended_at: Set(None),
            ..Default::default()
        };
        let Some(inserted) = aster_forge_db::lock::insert_locked(txn, row).await? else {
            return Err(AccountStoreError::GeneratedKeyTaken);
        };
        let id = InvitationId(*inserted.key());
        let [issued_at, expires_at] = inserted
            .stamp(
                self.clock(),
                [
                    (Column::IssuedAt, chrono::TimeDelta::zero()),
                    (Column::ExpiresAt, ttl),
                ],
            )
            .await
            .map_err(AccountStoreError::AfterInsert)?;
        Ok(LockedInvitation {
            invitation: Invitation {
                id,
                email: Some(email.as_str().to_owned()),
                state: State::Pending,
                issued_by,
                accepted_account: None,
                issued_at,
                expires_at,
                ended_at: None,
            },
            locked_at: issued_at,
        })
    }

    /// Ends the invitation `locked` holds as `ended`, at the time of its lock: revoked, or
    /// accepted by `accepted` (which then has its address: the row keeps none). Returns it as
    /// written.
    #[cfg(feature = "flows")]
    pub(crate) async fn end_invitation_in(
        &self,
        txn: &impl InTransaction,
        locked: LockedInvitation,
        ended: Ended,
        accepted: Option<AccountId>,
    ) -> Result<Invitation> {
        let LockedInvitation {
            mut invitation,
            locked_at,
        } = locked;
        let (status, state) = match ended {
            Ended::Accepted => (ACCEPTED, State::Accepted),
            Ended::Revoked => (REVOKED, State::Revoked),
        };
        let email = match ended {
            Ended::Accepted => None,
            Ended::Revoked => invitation.email.clone(),
        };
        #[expect(
            clippy::disallowed_methods,
            reason = "one row by its full primary key, under the lock the caller holds"
        )]
        let updated = Entity::update_many()
            .col_expr(Column::Status, Expr::value(status))
            .col_expr(Column::Email, Expr::value(email.clone()))
            .col_expr(
                Column::AcceptedAccountId,
                Expr::value(accepted.map(AccountId::get)),
            )
            .col_expr(Column::EndedAt, Expr::value(Some(locked_at)))
            .filter(Column::Id.eq(invitation.id.get()))
            .exec(txn)
            .await?;
        if updated.rows_affected != 1 {
            return Err(AccountStoreError::LifecycleMismatch);
        }
        invitation.email = email;
        invitation.state = state;
        invitation.accepted_account = accepted;
        invitation.ended_at = Some(locked_at);
        Ok(invitation)
    }

    /// The clock, for a read that holds no lock.
    fn unlocked_now(&self) -> Result<DateTime<Utc>> {
        self.clock
            .now_unlocked(WaitBound::NoLock)
            .map_err(AccountStoreError::Clock)
    }
}
