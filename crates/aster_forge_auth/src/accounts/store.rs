//! [`AccountStore`].

use aster_forge_db::clock::Clock;
use aster_forge_db::schema::{ForgeStore, ReverseDns, TableSpec, Verified};
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::login::LoginIdentifier;
use chrono::TimeDelta;
use sea_orm::{ConnectionTrait, DatabaseConnection};

use super::error::{AccountStoreError, Result};
use super::held::{
    AccountLock, Created, DeletedHeld, DeletedLock, Held, NewlyCreated, TakenAddress,
};
use super::holds::{self, Claim};
use super::list::{
    AccountFilter, AccountLabel, AccountPage, AccountPageQuery, AccountScope, AccountsRead,
    DeletedCursor, DeletedPage,
};
#[cfg(feature = "flows")]
use super::model::EmailStanding;
use super::model::{Account, LoginAccount, NewAccount};
use super::rows;
use crate::credentials::PasswordHash;
use crate::shared::setting::RegistrationWindow;
use crate::stage::{NoAccount, Open};
use crate::{AccountId, AccountPublicId, AuthTxn, SessionVersion};

/// The accounts domain: the name of the account table's migration set and [`AccountStore`]'s
/// `ForgeStore::DOMAIN`. Another domain whose tables reference accounts names it with
/// `ForgeMigrationSet::requires`.
pub const ACCOUNTS_DOMAIN: aster_forge_db::schema::ReverseDns =
    aster_forge_db::schema::ReverseDns::new("com.astercosm.forge.auth.accounts");

/// The `aster_forge_auth_accounts` table (feature `accounts`); see the
/// [module documentation](super).
///
/// It is a `ForgeStore` of [`ACCOUNTS_DOMAIN`]: built only from a `ForgeReady` whose verified set
/// contains the tables (`accounts::migrations()` extended), with the instance's
/// [`RegistrationWindow`] (`AccountStore::connect_with(&ready, window)`). Every transaction passed
/// to it must be on that same database.
#[derive(Clone)]
pub struct AccountStore {
    db: DatabaseConnection,
    pub(crate) clock: Clock,
    window: RegistrationWindow,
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
    /// How long a registration waits for its activation: the hold of a name tried with a taken
    /// address lasts as long.
    type Config = RegistrationWindow;

    fn tables() -> Vec<TableSpec> {
        let mut tables = rows::tables();
        tables.extend(holds::tables());
        tables
    }

    fn assemble(proof: Verified<Self>, window: RegistrationWindow) -> Self {
        let (db, clock) = proof.into_parts();
        Self { db, clock, window }
    }
}

impl AccountStore {
    /// The database the store was connected to: what the account flows and the upkeep begin
    /// their transactions on, so they cannot run on another one.
    pub(crate) const fn connection(&self) -> &DatabaseConnection {
        &self.db
    }

    /// The store's clock.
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

    /// Creates an active account and returns it locked. First it claims the username in the
    /// hold table (a placeholder row, locked: a concurrent `create` of the name waits for this
    /// transaction), and a live hold answers [`Created::UsernameTaken`]; then it inserts the
    /// account without reading first. With both the name and the address taken it reports the
    /// username. When neither is taken but the insert was refused, a key the store generated was
    /// (the id behind a lagging sequence, or the public id): it tries once more with new ones.
    ///
    /// One `create` per transaction: a refusal consumes the witness, and the transaction still
    /// holds the claim and the row of the account that has the name or address. Only the
    /// product's own SQL ([`TakenAddress::auth`]) and [`Self::hold_in`] can run in it after a
    /// taken address, nothing after a taken name; end it promptly, and try another candidate in
    /// a new transaction.
    ///
    /// `create` is the one place that tells whether a name is taken: it also sees the holds,
    /// which no lookup does. A product offers no other "is this name free" check, and a future
    /// rename or administrator's create of a name claims it the same way.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Clock`] and [`AccountStoreError::Database`] when the claim or the
    /// insert failed, [`AccountStoreError::GeneratedKeyTaken`] (retryable) when the generated keys
    /// were taken twice, and [`AccountStoreError::AfterInsert`] after the insert. Return every
    /// error, so the transaction rolls back (the claim's placeholder too).
    pub async fn create<'t>(
        &self,
        auth: AuthTxn<'t, Open, NoAccount>,
        new: NewAccount<'_>,
    ) -> Result<Created<'t>> {
        let claimed_at =
            match holds::claim(&auth.transaction(), &self.clock, new.username.as_str()).await? {
                Claim::Free(at) => at,
                Claim::Held => return Ok(Created::UsernameTaken),
            };
        Ok(
            match rows::insert(
                &auth.transaction(),
                &self.clock,
                new,
                TimeDelta::seconds(self.window.get::<i64>()),
            )
            .await?
            {
                rows::Insert::Inserted(account, now) => Created::Held(NewlyCreated::new(
                    Held::new(auth.account_locked(account.id()), account, now),
                )),
                rows::Insert::UsernameTaken => Created::UsernameTaken,
                rows::Insert::EmailTaken => Created::EmailTaken(TakenAddress {
                    auth,
                    username: new.username.as_str().to_owned(),
                    email: new.email.clone(),
                    claimed_at,
                }),
            },
        )
    }

    /// Holds the username a registration with a taken address claimed, in its transaction, for
    /// the store's [`RegistrationWindow`] from the claim, the window an account a registration
    /// with a free address made has to activate: `create` answers [`Created::UsernameTaken`] for
    /// it until [`Self::delete_expired_holds`] deletes it once it expired; an account that never
    /// activates is removed after the same window (`AccountFlows::delete_unactivated`). One
    /// update of the row the claim locked. Returns the address, for a notice to its owner.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Clock`] when the claim plus the window is a time the store cannot
    /// write, [`AccountStoreError::ClaimLost`] when the claimed row is not there to hold, and
    /// [`AccountStoreError::Database`]. Return it, so the transaction rolls back.
    pub async fn hold_in(&self, taken: TakenAddress<'_>) -> Result<NormalizedEmail> {
        let until = aster_forge_utils::time::storable(
            taken.claimed_at + chrono::TimeDelta::seconds(self.window.get::<i64>()),
        )
        .map_err(AccountStoreError::Clock)?;
        holds::hold(&taken.auth.transaction(), &taken.username, until).await?;
        Ok(taken.email)
    }

    /// Marks the held account's address as proven, at the time of its lock: the activation of an
    /// account awaiting it (the account flows). The account may sign in from then on, its status
    /// allowing.
    #[cfg(feature = "flows")]
    pub(crate) async fn prove_address_in(&self, held: &mut Held<'_>) -> Result<()> {
        let (id, at) = (held.account().id(), held.locked_at());
        rows::set_proven(&held.auth().transaction(), id, at).await?;
        let account = held.account_mut();
        account.standing = EmailStanding::Proven { at };
        account.registration_expires_at = None;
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
    /// not sign in (awaiting activation or a claim, or disabled) is absent here, as an unknown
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
    ///     let total = accounts.count_in(&snapshot, &filter, scope()).await?;
    ///     let page = accounts.page_in(&snapshot, AccountPageQuery { filter: &filter, scope: scope(), order, limit, cursor }).await?;
    ///     let profiles = users::find_by_ids(&snapshot, &page.ids()).await?;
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

    /// Whether any account ever existed, deleted ones included. First-run setup asks this, under
    /// the product's own setup lock: counting live accounts would offer the setup again once every
    /// account is deleted.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Database`].
    pub async fn any_ever_in(&self, conn: &impl ConnectionTrait) -> Result<bool> {
        rows::any_ever(conn).await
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
