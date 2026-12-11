//! [`AccountStore`].

use aster_forge_db::clock::Clock;
use aster_forge_db::schema::{ForgeStore, TableSpec, Verified};
use aster_forge_utils::reverse_dns::ReverseDns;
#[cfg(feature = "external")]
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::login::LoginIdentifier;
#[cfg(feature = "flows")]
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::{ConnectionTrait, DatabaseConnection};

use super::error::{AccountStoreError, Result};
use super::first_account;
use super::held::{AccountLock, DeletedHeld, DeletedLock, Held, NewlyCreated, TakenAddress};
use super::holds::{self, Claim};
#[cfg(feature = "flows")]
use super::lifecycle::Password;
use super::lifecycle::{self, Decision, Effects, Event, Live, State};
use super::list::{
    AccountFilter, AccountLabel, AccountPage, AccountPageQuery, AccountScope, AccountsRead,
    DeletedCursor, DeletedPage,
};
#[cfg(feature = "flows")]
use super::model::EmailStanding;
use super::model::{Account, LoginAccount, NewRow, RowStanding};
use super::rows;
use crate::credentials::PasswordHash;
use crate::stage::{NoAccount, Open};
use crate::{AccountId, AccountPublicId, AuthTxn, SessionVersion};

/// The accounts domain: the name of the account table's migration set and [`AccountStore`]'s
/// `ForgeStore::DOMAIN`. Another domain whose tables reference accounts names it with
/// `ForgeMigrationSet::requires`.
pub const ACCOUNTS_DOMAIN: aster_forge_utils::reverse_dns::ReverseDns =
    aster_forge_utils::reverse_dns::ReverseDns::new("com.astercosm.forge.auth.accounts");

/// The `aster_forge_auth_accounts` table (feature `accounts`); see the
/// [module documentation](super).
///
/// It is a `ForgeStore` of [`ACCOUNTS_DOMAIN`]: built only from a `ForgeReady` whose verified set
/// contains the tables (`accounts::migrations()` extended), `AccountStore::connect(&ready, ())`.
/// It has no setting of its own: a registration's window comes from the account flows' policy
/// at the registration, so it follows a configuration reload. Every transaction passed to it
/// must be on that same database.
#[derive(Clone)]
pub struct AccountStore {
    db: DatabaseConnection,
    pub(crate) clock: Clock,
}

impl std::fmt::Debug for AccountStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AccountStore")
            .finish_non_exhaustive()
    }
}

impl ForgeStore for AccountStore {
    const DOMAIN: ReverseDns = ACCOUNTS_DOMAIN;
    type Config = ();

    fn tables() -> Vec<TableSpec> {
        let mut tables = rows::tables();
        tables.extend(holds::tables());
        tables.extend(first_account::tables());
        tables
    }

    fn assemble(proof: Verified<Self>, (): ()) -> Self {
        let (db, clock) = proof.into_parts();
        Self { db, clock }
    }
}

impl AccountStore {
    /// The database the store was connected to: what the account flows and the upkeep begin
    /// their transactions on, so they cannot run on another one.
    #[cfg(feature = "flows")]
    pub(crate) const fn connection(&self) -> &DatabaseConnection {
        &self.db
    }

    /// The store's clock.
    #[cfg(feature = "flows")]
    pub(super) const fn clock(&self) -> &Clock {
        &self.clock
    }

    /// Locks the live account `id`, the first lock of the order. For work that no session
    /// authorises: a product's own token refresh (check the old token again under this lock), a
    /// system task. Call it before any other statement of the transaction, the product's earlier
    /// locks aside. On `MySQL` a lock on an id that does not exist takes a gap lock that holds back
    /// new accounts: end the transaction promptly on [`AccountLock::NotFound`].
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::CorruptRow`],
    /// [`AccountStoreError::Clock`] or
    /// [`AccountStoreError::Database`]; nothing was
    /// written.
    pub async fn lock<'t>(
        &self,
        auth: AuthTxn<'t, Open, NoAccount>,
        id: AccountId,
    ) -> Result<AccountLock<'t>> {
        Ok(match self.hold(auth, id).await? {
            Some(held) => AccountLock::Held(held),
            None => AccountLock::NotFound,
        })
    }

    /// Locks a deleted account, for one batch of the product's purge of its content. A live or
    /// unknown id is [`DeletedLock::NotDeleted`]: a purge never runs for a live account.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::CorruptRow`] for a
    /// deleted row that still holds anything of a live
    /// account, [`AccountStoreError::Clock`] or
    /// [`AccountStoreError::Database`]; nothing was
    /// written.
    pub async fn lock_deleted<'t>(
        &self,
        auth: AuthTxn<'t, Open, NoAccount>,
        id: AccountId,
    ) -> Result<DeletedLock<'t>> {
        Ok(
            match rows::lock_deleted(&auth.transaction(), &self.clock, id).await? {
                Some((account, now)) => {
                    DeletedLock::Held(DeletedHeld::new(auth.account_locked(id), account, now))
                }
                None => DeletedLock::NotDeleted,
            },
        )
    }

    /// Creates the account `new` describes and returns it locked: the one writer of every
    /// creation, behind the flows that decide it (`AccountFlows::create_account_in` for an
    /// administrator's, `AccountFlows::register_in` for a registration, the external sign-in for
    /// an account a provider vouched for, and invitations). First it claims the username in the
    /// hold table (a placeholder row, locked: a concurrent creation of the name waits for this
    /// transaction), and a live hold answers [`CreatedRow::UsernameTaken`]; then it inserts the
    /// account without reading first. With both the name and the address taken it reports the
    /// username. When neither is taken but the insert was refused, a key the store generated was
    /// (the id behind a lagging sequence, or the public id): it tries once more with new ones.
    /// The first account created here also records that an account existed
    /// ([`Self::any_ever_in`]), in the same transaction.
    ///
    /// `auth` is at `Open`, `NoAccount`: no lock of the account flows' order is taken yet, with two
    /// exceptions the witness does not record. An administrator's creation
    /// (`AccountFlows::create_account_in`) locks the acting administrator's account and session
    /// first (`lock_actor_in`, which leaves the witness here), and the external sign-in tries its
    /// next name in the transaction a taken one left, which keeps that try's claim or its shared
    /// lock on the account that has the name. Their claim, and their shared read after a refused
    /// insert, then wait with an account locked: waits outside the lock order, which the database
    /// breaks with a retryable error when they close a cycle (see "Waits outside the order" on
    /// [`AuthTxn`]).
    ///
    /// One creation per transaction: a refusal consumes the witness, and the transaction still
    /// holds the claim and the row of the account that has the name or address. Only the
    /// product's own SQL ([`TakenAddress::auth`]) can run in it after a taken address; end it
    /// promptly, and try another candidate in a new transaction.
    ///
    /// It is the one place that tells whether a name is taken: it also sees the holds, which no
    /// lookup does. A product offers no other "is this name free" check, and a rename claims a
    /// name the same way (`claim_name_in`).
    ///
    /// A row awaiting activation ([`RowStanding::AwaitingActivation`]) gets a registration
    /// window: it ends one window after the claim ([`Account::registration_expires_at`]), and the
    /// claimed name is held until the same end, exactly as `AccountFlows::register_in` holds the
    /// name of a registration with a taken address (the end [`CreatedRow::EmailTaken`] carries).
    /// Both registrations then free their name in one way only: when
    /// `AccountFlows::delete_unactivated` deletes that hold, in the transaction that removes the
    /// account if it never activated.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Clock`] and [`AccountStoreError::Database`] when the claim, the
    /// insert or a write after it failed, [`AccountStoreError::GeneratedKeyTaken`] (retryable)
    /// when the generated keys were taken twice, [`AccountStoreError::AfterInsert`] when the new
    /// row's times could not be set, and [`AccountStoreError::ClaimLost`] when the claimed name
    /// could not be held. Return every error, so the transaction rolls back (the claim's
    /// placeholder too).
    #[cfg_attr(
        not(any(feature = "flows", feature = "test-support")),
        expect(
            dead_code,
            reason = "only the account flows and the test support create accounts"
        )
    )]
    pub(crate) async fn create_row<'t>(
        &self,
        auth: AuthTxn<'t, Open, NoAccount>,
        new: NewRow<'_>,
    ) -> Result<CreatedRow<'t>> {
        #[cfg_attr(
            not(feature = "flows"),
            expect(
                unused_variables,
                reason = "only a registration's window starts at the claim"
            )
        )]
        let claimed_at =
            match holds::claim(&auth.transaction(), &self.clock, new.username.as_str()).await? {
                Claim::Free(at) => at,
                Claim::Held => return Ok(CreatedRow::UsernameTaken(auth)),
            };
        let registration_ends = match new.standing {
            #[cfg(feature = "flows")]
            RowStanding::AwaitingActivation(window) => Some(registration_end(claimed_at, window)?),
            RowStanding::Assumed => None,
        };
        Ok(
            match rows::insert(&auth.transaction(), &self.clock, new, registration_ends).await? {
                rows::Insert::Inserted(account, now) => {
                    first_account::record(&auth.transaction(), account.created_at()).await?;
                    if let Some(until) = registration_ends {
                        holds::hold(&auth.transaction(), new.username.as_str(), until).await?;
                    }
                    CreatedRow::Held(NewlyCreated::new(Held::new(
                        auth.account_locked(account.id()),
                        account,
                        now,
                    )))
                }
                rows::Insert::UsernameTaken => CreatedRow::UsernameTaken(auth),
                rows::Insert::EmailTaken => CreatedRow::EmailTaken {
                    taken: TakenAddress { auth },
                    #[cfg(feature = "flows")]
                    registration_ends,
                },
            },
        )
    }

    /// Holds the username a registration with a taken address claimed, in its transaction, until
    /// `until`: the end of the registration window from the claim that [`Self::create_row`]
    /// computed and gave back, the same end as the window and the hold of an account a
    /// registration with a free address creates. A creation
    /// answers [`Created::UsernameTaken`] for the name until `AccountFlows::delete_unactivated`
    /// deletes the hold once it expired, the one way either registration's name is freed. One
    /// update of the row the claim locked.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::ClaimLost`] when the claimed row is not there to hold, and
    /// [`AccountStoreError::Database`]. Return it, so the transaction rolls back.
    #[cfg(feature = "flows")]
    pub(crate) async fn hold_in(
        taken: &TakenAddress<'_>,
        username: &str,
        until: DateTime<Utc>,
    ) -> Result<()> {
        holds::hold(&taken.auth.transaction(), username, until).await
    }

    /// Marks the held account's address as proven, at the time of its lock: the activation of an
    /// account awaiting it (the account flows), or an accepted email code to an assumed address.
    /// The account may sign in from then on, its status allowing.
    #[cfg(feature = "flows")]
    pub(crate) async fn prove_address_in<S>(&self, held: &mut Held<'_, S>) -> Result<()> {
        let (id, at) = (held.account().id(), held.locked_at());
        rows::set_proven(&held.auth().transaction(), id, at).await?;
        let account = held.account_mut();
        account.standing = EmailStanding::Proven { at };
        account.registration_expires_at = None;
        Ok(())
    }

    /// Sets the held account's password by a password reset, at the time of its lock: the hash,
    /// no password change due, the address proven (the mail proved it: an account awaiting
    /// activation leaves its registration window, so the removal leaves it alone), and the access
    /// review due. The account flows' reset confirmation bumps the session version with it.
    #[cfg(feature = "flows")]
    pub(crate) async fn reset_password_in(
        &self,
        held: &mut Held<'_>,
        hash: &PasswordHash,
    ) -> Result<()> {
        let (id, at) = (held.account().id(), held.locked_at());
        rows::set_reset_password(&held.auth().transaction(), id, hash, at).await?;
        let account = held.account_mut();
        account.password = Password::Set;
        account.standing = EmailStanding::Proven { at };
        account.registration_expires_at = None;
        account.access_review_due = true;
        account.pending_email = false;
        Ok(())
    }

    /// Sets the password the held account chose for itself (the account flows' password change),
    /// with no change due: the hash only, in its transaction. The session version and the links
    /// are the flow's.
    #[cfg(feature = "flows")]
    pub(crate) async fn change_own_password_in<S>(
        &self,
        held: &mut Held<'_, S>,
        hash: &PasswordHash,
    ) -> Result<()> {
        let (id, at) = (held.account().id(), held.locked_at());
        rows::row_write::write(
            &held.auth().transaction(),
            id,
            &rows::row_write::RowWrite::OwnPassword(hash),
            at,
        )
        .await?;
        let account = held.account_mut();
        account.password = Password::Set;
        Ok(())
    }

    /// Finishes the held account's access review, at any stage: its new sessions are no longer
    /// restricted to `Restriction::ReviewAccess`. The product calls it in the transaction of its
    /// review page's answer, holding the account through the review session
    /// (`lock_session` with an `AccessReviewProof`), or at once when there is nothing to choose;
    /// then it issues a normal session. Nothing happens to an account without a review due.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Database`]; return it so the transaction rolls back.
    pub async fn finish_access_review_in<S>(&self, held: &mut Held<'_, S>) -> Result<()> {
        let state = State::Live(Live::of(held.account(), held.locked_at()));
        let transition = match lifecycle::next(state, &mut Event::FinishAccessReview) {
            Decision::Next(transition) => transition,
            Decision::Refused(_) => return Ok(()),
            Decision::Need(_) => return Err(AccountStoreError::LifecycleMismatch),
        };
        // Only the row: this store has no other effect to write.
        let writes = Effects {
            writes: transition.effects.writes.clone(),
            ..Effects::default()
        };
        if transition.effects != writes {
            return Err(AccountStoreError::LifecycleMismatch);
        }
        for write in &transition.effects.writes {
            self.write_in(held, write).await?;
        }
        if State::Live(Live::of(held.account(), held.locked_at())) != transition.state {
            return Err(AccountStoreError::LifecycleMismatch);
        }
        Ok(())
    }

    /// Stores a stronger hash of the password that just passed
    /// ([`VerifiedCredential::needs_rehash`](crate::credentials::VerifiedCredential::needs_rehash)), in one
    /// statement outside any transaction. It returns `false` and writes nothing when the hash is
    /// no longer the one `login` was read with: a password changed meanwhile is never undone.
    /// Sessions stay.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Database`].
    pub async fn rehash(&self, login: &LoginAccount, new: &PasswordHash) -> Result<bool> {
        match &login.password_hash {
            Some(old) => rows::replace_hash(&self.db, login.account.id(), old, new).await,
            None => Ok(false),
        }
    }

    /// The live account `id`.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::CorruptRow`] or
    /// [`AccountStoreError::Database`].
    pub async fn find_in(
        &self,
        conn: &impl ConnectionTrait,
        id: AccountId,
    ) -> Result<Option<Account>> {
        rows::find(conn, id).await
    }

    /// The live account with the address `email`, read without a lock: to know whom a flow is
    /// for before its transaction, which locks that account first and checks again.
    ///
    /// # Errors
    ///
    /// As [`Self::find_in`].
    #[cfg(feature = "external")]
    pub(crate) async fn find_by_email_in(
        &self,
        conn: &impl ConnectionTrait,
        email: &NormalizedEmail,
    ) -> Result<Option<Account>> {
        rows::find_by_email(conn, email).await
    }

    /// The live account with the public id `public_id` (a token's `sub`).
    ///
    /// # Errors
    ///
    /// As [`Self::find_in`].
    pub async fn find_public_in(
        &self,
        conn: &impl ConnectionTrait,
        public_id: AccountPublicId,
    ) -> Result<Option<Account>> {
        rows::find_public(conn, public_id).await
    }

    /// The live account `identifier` names, with its hash, if it may sign in: the sign-in lookup
    /// of [`CredentialVerifier::verify`](crate::credentials::CredentialVerifier::verify). An account that may
    /// not sign in (awaiting activation, or disabled) is absent here, as an unknown
    /// name is: the verifier runs its dummy hash, never the account's own, counts the failure
    /// toward the backoff and answers alike, so a right password never resets the backoff for
    /// it and sign-in does not tell such an account from none (47, 2026-12-09). Products show a
    /// standing "Not activated yet? Send the activation link again" hint on the sign-in page.
    ///
    /// # Errors
    ///
    /// As [`Self::find_in`].
    pub async fn find_login_in(
        &self,
        conn: &impl ConnectionTrait,
        identifier: &LoginIdentifier,
    ) -> Result<Option<LoginAccount>> {
        Ok(rows::find_login(conn, identifier)
            .await?
            .filter(|login| login.account().may_sign_in()))
    }

    /// The live account `identifier` names, with its hash, whatever its standing and status: the
    /// account flows' lookup (a reset or an activation mail asked for, an activation's password
    /// check), which decide on the account's state themselves.
    #[cfg(feature = "flows")]
    pub(crate) async fn find_any_login_in(
        &self,
        conn: &impl ConnectionTrait,
        identifier: &LoginIdentifier,
    ) -> Result<Option<LoginAccount>> {
        rows::find_login(conn, identifier).await
    }

    /// The live accounts among `ids`, in id order: a product's page of its own rows gets their
    /// account fields here. Unknown and deleted ids are left out, unreadable rows set aside; any
    /// number of ids is read in as many statements as the backend's bind limit needs.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Database`].
    pub async fn find_many_in(
        &self,
        conn: &impl ConnectionTrait,
        ids: &[AccountId],
    ) -> Result<AccountsRead<Account>> {
        rows::find_many(conn, ids).await
    }

    /// How many live accounts `filter` and `scope` keep: the one way to count accounts, also the
    /// total a page shows (count it in the page's snapshot).
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Database`].
    pub async fn count_in(
        &self,
        conn: &impl ConnectionTrait,
        filter: &AccountFilter,
        scope: Option<AccountScope>,
    ) -> Result<u64> {
        rows::count(conn, filter, scope).await
    }

    /// One page of live accounts in a Forge order (keyset paging: each page continues strictly
    /// after the previous page's cursor, never by offset). It counts nothing: a list that shows a
    /// total calls [`Self::count_in`] with the same filter and scope. Pass a read snapshot
    /// (`aster_forge_db::transaction::with_read_snapshot`) shared with the count and the product's
    /// reads of its own rows, so they agree; the store cannot check that it is one.
    ///
    /// ```ignore
    /// with_read_snapshot(&db, async |snapshot| {
    ///     let scope = || role.map(|role| AccountScope::ids(users::Entity::find().filter(users::Column::Role.eq(role)), users::Column::Id));
    ///     let total = accounts.count_in(snapshot, &filter, scope()).await?;
    ///     let page = accounts.page_in(snapshot, AccountPageQuery { filter: &filter, scope: scope(), order, limit, cursor }).await?;
    ///     let profiles = users::find_by_ids(snapshot, &page.ids()).await?;
    ///     Ok((page, total, profiles))
    /// })
    /// .await
    /// ```
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::CursorOrderMismatch`] for a cursor of another order, or
    /// [`AccountStoreError::Database`].
    pub async fn page_in(
        &self,
        conn: &impl ConnectionTrait,
        query: AccountPageQuery<'_>,
    ) -> Result<AccountPage> {
        rows::page(conn, query).await
    }

    /// Deleted accounts, newest deletion first, and how many there are: for an administrator's
    /// view of deleted accounts, such as releasing a reserved username. A deleted row stays for
    /// good, so this says nothing about a product's own work on an account; a product that shows
    /// such work pages its own records of it and takes the names from [`Self::labels_in`].
    /// Unreadable rows are set aside.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Database`].
    pub async fn page_deleted_in(
        &self,
        conn: &impl ConnectionTrait,
        limit: u64,
        cursor: Option<DeletedCursor>,
    ) -> Result<DeletedPage> {
        rows::page_deleted(conn, limit, cursor).await
    }

    /// The labels of the accounts among `ids`, live and deleted, in id order: the names history
    /// (an audit entry, a share) shows. Unknown ids are left out, unreadable rows set aside.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Database`].
    pub async fn labels_in(
        &self,
        conn: &impl ConnectionTrait,
        ids: &[AccountId],
    ) -> Result<AccountsRead<AccountLabel>> {
        rows::labels(conn, ids).await
    }

    /// Whether an account was ever created or imported here, whatever became of it. First-run
    /// setup asks this, under the product's own setup lock. It reads a row written in the
    /// transaction of the first account's creation or import and never deleted, not the account
    /// rows: counting live accounts would offer the setup again once every account is deleted, and
    /// counting rows would once the last account, one that never activated, is removed
    /// (`AccountFlows::delete_unactivated`).
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Database`].
    pub async fn any_ever_in(&self, conn: &impl ConnectionTrait) -> Result<bool> {
        Ok(first_account::recorded(conn).await?)
    }

    /// The live account `id`, locked.
    pub(crate) async fn hold<'t>(
        &self,
        auth: AuthTxn<'t, Open, NoAccount>,
        id: AccountId,
    ) -> Result<Option<Held<'t>>> {
        Ok(rows::lock(&auth.transaction(), &self.clock, id)
            .await?
            .map(|(account, now)| Held::new(auth.account_locked(id), account, now)))
    }

    /// The account `id`, locked, if it may sign in and its sessions still are of `version`.
    pub(crate) async fn hold_signed_in<'t>(
        &self,
        auth: AuthTxn<'t, Open, NoAccount>,
        id: AccountId,
        version: SessionVersion,
    ) -> Result<Option<Held<'t>>> {
        Ok(self.hold(auth, id).await?.filter(|held| {
            held.account().may_sign_in() && held.account().session_version() == version
        }))
    }
}

/// What [`AccountStore::create_row`] did, with the transaction back when the name is taken, so a
/// caller can claim another in it.
#[derive(Debug)]
#[cfg_attr(
    not(any(feature = "flows", feature = "test-support")),
    expect(
        dead_code,
        reason = "only the account flows and the test support read a creation"
    )
)]
pub(crate) enum CreatedRow<'t> {
    Held(NewlyCreated<'t>),
    UsernameTaken(
        #[cfg_attr(
            not(feature = "external"),
            expect(
                dead_code,
                reason = "only the external sign-in claims another name in it"
            )
        )]
        AuthTxn<'t, Open, NoAccount>,
    ),
    EmailTaken {
        taken: TakenAddress<'t>,
        /// The end of a registration's window from the claim, awaiting activation: until when
        /// the account flows hold the name. `None` for a row that awaits nothing.
        #[cfg(feature = "flows")]
        registration_ends: Option<DateTime<Utc>>,
    },
}

/// The end of a registration window of `window` that starts at `claimed_at`, as the store can
/// write it: the account's [`Account::registration_expires_at`] and its name's hold alike.
#[cfg(feature = "flows")]
fn registration_end(
    claimed_at: DateTime<Utc>,
    window: crate::shared::setting::RegistrationWindow,
) -> Result<DateTime<Utc>> {
    use aster_forge_utils::time::{TimestampProblem, storable};
    // A clock reading plus at most 30 days: past chrono's range only on a corrupt clock.
    let end = claimed_at
        .checked_add_signed(TimeDelta::seconds(window.get::<i64>()))
        .ok_or(AccountStoreError::Clock(TimestampProblem::AfterYear9999))?;
    storable(end).map_err(AccountStoreError::Clock)
}
