//! [`AccountStore`].

use aster_forge_db::clock::Clock;
use aster_forge_db::schema::{ForgeStore, ReverseDns, TableSpec, Verified};
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::login::LoginIdentifier;
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::{ConnectionTrait, DatabaseConnection};

use super::error::{AccountStoreError, Result};
use super::held::{
    AccountLock, Actor, AdminHeld, AdminLock, ContinuedLock, Created, DeletedHeld, DeletedLock,
    Held, HeldSession, HoldsAccount, NewlyCreated, ReverifyLock, SessionLock, SignInLock,
    TakenAddress,
};
use super::holds::{self, Claim};
use super::list::{
    AccountFilter, AccountLabel, AccountPage, AccountPageQuery, AccountScope, AccountsRead,
    DeletedCursor, DeletedPage,
};
#[cfg(feature = "account-flows")]
use super::model::EmailStanding;
use super::model::{Account, LoginAccount, NewAccount};
use super::pending::PendingLookup;
use super::proof::sealed::Proven as _;
use super::proof::{FirstFactor, RECENT_SIGN_IN, Recency, SessionKind, SessionProof};
use super::rows;
use super::sign_in::{Continued, InPlace, NewSession, PendingSignIn};
use crate::ACCOUNTS_DOMAIN;
use crate::account::stage::{self, NoAccount, Open};
use crate::setting::RegistrationWindow;
use crate::{AccountId, AccountPublicId, AuthTxn, PasswordHash, SessionVersion};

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
    clock: Clock,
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
    /// [`AccountStoreError::CorruptRow`], [`AccountStoreError::Clock`] or
    /// [`AccountStoreError::Database`]; nothing was written.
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

    /// Locks the account a first factor passed for, to sign it in in this transaction. It is
    /// [`SignInLock::Refused`] when the account may not sign in, or its session version moved
    /// since the factor passed; otherwise [`SignInLock::Pending`], which signs nobody in until the
    /// second-factor step completes it in this transaction ([`PendingSignIn`]).
    ///
    /// A product that answers "activate your account first" reads [`Account::standing`] before
    /// this.
    ///
    /// # Errors
    ///
    /// As [`Self::lock`].
    pub async fn lock_first_factor<'t>(
        &self,
        auth: AuthTxn<'t, Open, NoAccount>,
        by: &FirstFactor,
    ) -> Result<SignInLock<'t>> {
        Ok(
            match self
                .hold_signed_in(auth, by.account, by.session_version)
                .await?
            {
                Some(held) => {
                    SignInLock::Pending(PendingSignIn::new(held, NewSession::new(by.factors)))
                }
                None => SignInLock::Refused,
            },
        )
    }

    /// Continues the pending sign-in `found` ([`Sessions::find_pending`](super::Sessions::find_pending),
    /// on the connection before this transaction), to complete it in this transaction with the
    /// second factor. The account's lock is the first statement; then the row is locked by its key
    /// at the `Flow` stage and checked again (the token, the account, the version, the expiry). It
    /// is [`ContinuedLock::SignInAgain`] when:
    ///
    /// - the row is gone: completed by another request (a token signs in once), dropped as the
    ///   oldest beyond [`PENDING_SIGN_INS_KEPT`](super::PENDING_SIGN_INS_KEPT), or cleaned;
    /// - it expired ([`PENDING_SIGN_IN_LIFETIME`](super::PENDING_SIGN_IN_LIFETIME));
    /// - the account's session version moved since the first factor passed (a password change,
    ///   "sign out everywhere");
    /// - the account may no longer sign in.
    ///
    /// In the last three the row can never complete, so it is deleted in this transaction, with
    /// the product's extras: commit, and the token then finds nothing.
    ///
    /// Read the product's extras of the sign-in (by [`PendingSignIn::pending_id`]) at the `Flow`
    /// stage, then hand the code to the second-factor step (`MfaStore::second_factor_in`, feature
    /// `mfa`). Completing deletes the row; a wrong code or a spent budget leaves it for another try.
    ///
    /// # Errors
    ///
    /// As [`Self::lock`].
    pub async fn continue_sign_in<'t>(
        &self,
        auth: AuthTxn<'t, Open, NoAccount>,
        found: &PendingLookup,
    ) -> Result<ContinuedLock<'t>> {
        let Some(held) = self.hold(auth, found.account).await? else {
            return Ok(ContinuedLock::SignInAgain);
        };
        let held = held.advance::<stage::Flow>();
        let txn = held.auth().transaction();
        let aster_forge_db::lock::LockedOne::Found(row) =
            super::pending::lock(&txn, &found.id).await?
        else {
            return Ok(ContinuedLock::SignInAgain);
        };
        let row = row.into_row();
        if row.token_hash != found.token_hash || row.account_id != held.account().id().get() {
            return Ok(ContinuedLock::SignInAgain);
        }
        let account = held.account();
        let current = account.may_sign_in()
            && u64::try_from(row.session_version).ok() == Some(account.session_version().value())
            && held.locked_at() < row.expires_at;
        if !current {
            // It can never complete: gone now, with the product's extras, not at its expiry.
            super::pending::delete(&txn, &row.id).await?;
            return Ok(ContinuedLock::SignInAgain);
        }
        Ok(ContinuedLock::Pending(PendingSignIn::new(
            held,
            Continued::new(row.id),
        )))
    }

    /// Locks the account of a session, then the session's own row (`FOR UPDATE`), for something
    /// its user does. The session is judged under both: it is [`SessionLock::SignInAgain`] when
    /// it was revoked or expired, the account's sessions were ended, the account may no longer
    /// sign in, or the sign-in (the row's sign-in time) is not `recency`.
    ///
    /// `by` is the proof the operation asks for ([`SessionKind`]): a
    /// [`SessionProof`](super::SessionProof) for anything a signed-in user does, a
    /// [`PasswordChangeProof`](super::PasswordChangeProof) for changing the own password, an
    /// [`AccessReviewProof`](super::AccessReviewProof) for the access review. A restricted
    /// session makes only the last two.
    ///
    /// Insert everything that gives access in this transaction, through the
    /// [`HeldSession`](super::HeldSession): with [`Recency::Recent`] a passkey or an app password,
    /// with [`Recency::Any`] a share. A revoke of this session waits for the transaction, so the
    /// insert can't land after it.
    ///
    /// # Errors
    ///
    /// As [`Self::lock`].
    pub async fn lock_session<'t, P: SessionKind>(
        &self,
        auth: AuthTxn<'t, Open, NoAccount>,
        by: &P,
        recency: Recency,
    ) -> Result<SessionLock<'t>> {
        let session = by.proven();
        let Some(held) = self
            .hold_signed_in(auth, session.account, session.session_version)
            .await?
        else {
            return Ok(SessionLock::SignInAgain);
        };
        let Some(row) = live_row(
            &held.auth().transaction(),
            held.account(),
            held.locked_at(),
            session,
        )
        .await?
        else {
            return Ok(SessionLock::SignInAgain);
        };
        if recency == Recency::Recent && !is_recent(row.signed_in_at, held.locked_at()) {
            return Ok(SessionLock::SignInAgain);
        }
        Ok(SessionLock::Held(HeldSession::new(
            held,
            session.session.clone(),
        )))
    }

    /// "Confirm it's you" in a live session: the user is to prove again who they are, and the
    /// session is to count as just signed in. It is [`ReverifyLock::Pending`] when, under the
    /// account's lock, the session is live (its version is current and the account may sign in);
    /// else [`ReverifyLock::SignInAgain`], with nothing written.
    ///
    /// The pending confirmation is completed by the second-factor step in this transaction
    /// (`MfaStore::second_factor_in`, or
    /// [`NoSecondFactors::sign_in`](super::NoSecondFactors::sign_in)) with what the user gave, a
    /// [`ReverifyInput`](super::ReverifyInput): the live session already counts as one factor, so
    /// an account with TOTP confirms with its code alone (or a passkey with user verification),
    /// and one without confirms with a password or a passkey. Only that step gives the
    /// [`Reverified`](super::Reverified), and it writes this session's sign-in time itself; the
    /// session version does not move, so no session ends. Then the product repeats the action
    /// that asked for a recent sign-in.
    ///
    /// # Errors
    ///
    /// As [`Self::lock`].
    pub async fn reverify<'t>(
        &self,
        auth: AuthTxn<'t, Open, NoAccount>,
        session: &SessionProof,
    ) -> Result<ReverifyLock<'t>> {
        let session = session.proven();
        let Some(held) = self
            .hold_signed_in(auth, session.account, session.session_version)
            .await?
        else {
            aster_forge_logging::debug!(reason = "session", "reverify refused");
            return Ok(ReverifyLock::SignInAgain);
        };
        // The session's own row, locked for the sign-in time the confirmation writes.
        if live_row(
            &held.auth().transaction(),
            held.account(),
            held.locked_at(),
            session,
        )
        .await?
        .is_none()
        {
            aster_forge_logging::debug!(reason = "session", "reverify refused");
            return Ok(ReverifyLock::SignInAgain);
        }
        Ok(ReverifyLock::Pending(PendingSignIn::new(
            held,
            InPlace::new(session.session.clone()),
        )))
    }

    /// Locks the target of an administrative change and the account acting on it, in ascending id
    /// order (once when they are the same), as the first statements of the transaction, the
    /// product's earlier locks aside. The actor is judged under its lock: it is
    /// [`AdminLock::SignInAgain`] when [`Actor::Session`]'s sessions ended, the actor may no
    /// longer sign in, or its sign-in is not `recency` on the clock read after both locks
    /// ([`Actor::Offline`] has no sign-in and ignores it). A target that is not a live account is
    /// [`AdminLock::NotFound`]; a disabled one is held. Which changes ask for a recent sign-in is
    /// the caller's choice.
    ///
    /// On `MySQL` a lock on an id that does not exist takes a gap lock that holds back new
    /// accounts: end the transaction promptly on [`AdminLock::NotFound`].
    ///
    /// Every administrative write goes through the [`AdminHeld`] this returns; whether the actor
    /// may make the change is the product's decision, made on the rows it holds.
    ///
    /// # Errors
    ///
    /// As [`Self::lock`].
    pub async fn lock_for_admin<'t>(
        &self,
        auth: AuthTxn<'t, Open, NoAccount>,
        by: &Actor<'_>,
        target: AccountId,
        recency: Recency,
    ) -> Result<AdminLock<'t>> {
        let txn = auth.transaction();
        let session = match by {
            Actor::Session(proof) => Some(proof.proven()),
            Actor::Offline => None,
        };
        let (first, second) = match session.map(|session| session.account) {
            Some(actor) if actor < target => (actor, Some(target)),
            Some(actor) if actor > target => (target, Some(actor)),
            _ => (target, None),
        };
        let first_row = rows::lock(&txn, &self.clock, first).await?;
        let second_row = match second {
            Some(id) => rows::lock(&txn, &self.clock, id).await?,
            None => None,
        };
        let row_of = |id: AccountId| {
            if id == first {
                first_row.as_ref()
            } else {
                second_row.as_ref()
            }
        };
        // The clock after both locks: the later of the two readings.
        let Some(locked_at) = [first_row.as_ref(), second_row.as_ref()]
            .into_iter()
            .flatten()
            .map(|(_, read)| *read)
            .max()
        else {
            // Neither account is live: an actor's ended session answers first.
            return Ok(match session {
                Some(_) => AdminLock::SignInAgain,
                None => AdminLock::NotFound,
            });
        };
        let actor = match session {
            None => None,
            Some(session) => {
                let Some((actor, _)) = row_of(session.account) else {
                    return Ok(AdminLock::SignInAgain);
                };
                if actor.session_version() != session.session_version {
                    return Ok(AdminLock::SignInAgain);
                }
                // The actor's session row, after both account locks.
                let Some(row) = live_row(&txn, actor, locked_at, session).await? else {
                    return Ok(AdminLock::SignInAgain);
                };
                if recency == Recency::Recent && !is_recent(row.signed_in_at, locked_at) {
                    return Ok(AdminLock::SignInAgain);
                }
                Some(actor.id())
            }
        };
        let Some((account, _)) = row_of(target) else {
            return Ok(AdminLock::NotFound);
        };
        Ok(AdminLock::Held(AdminHeld::new(
            Held::new(auth.account_locked(target), account.clone(), locked_at),
            actor,
        )))
    }

    /// Locks a deleted account, for one batch of the product's purge of its content. A live or
    /// unknown id is [`DeletedLock::NotDeleted`]: a purge never runs for a live account.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::CorruptRow`] for a deleted row that still holds anything of a live
    /// account, [`AccountStoreError::Clock`] or [`AccountStoreError::Database`]; nothing was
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

    /// Ends every session of the held account ("sign out everywhere": every live session row is
    /// revoked in this transaction), and every first factor that passed but has no session yet: the account's own [`Held`], or an administrator's
    /// [`AdminHeld`] (its target). Returns the new version, which the held account has too.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::SessionVersionExhausted`] or [`AccountStoreError::Database`]; nothing
    /// was written.
    pub async fn bump_session_version<H: HoldsAccount>(
        &self,
        held: &mut H,
    ) -> Result<SessionVersion> {
        let (account, current) = {
            let account = held.held_mut();
            (account.id(), account.session_version())
        };
        let exhausted = || AccountStoreError::SessionVersionExhausted { account };
        let next = current.next().map_err(|_| exhausted())?;
        let stored = i64::try_from(next.value()).map_err(|_| exhausted())?;
        rows::set_session_version(&held.transaction(), account, stored, held.read_at()).await?;
        // Every live session ends with the version: revoked in the same transaction.
        super::sessions::rows::revoke_live(
            &held.transaction(),
            account,
            held.read_at(),
            super::sessions::rows::LiveOf::Every,
        )
        .await?;
        held.held_mut().session_version = next;
        Ok(next)
    }

    /// Holds the username a registration with a taken address claimed, in its transaction, for
    /// the store's [`RegistrationWindow`] from the claim, as long as an account a registration
    /// with a free address made keeps it: `create` answers [`Created::UsernameTaken`] for it
    /// until [`Self::delete_expired_holds`] deletes it once it expired. One update of the row
    /// the claim locked. Returns the address, for a notice to its owner.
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
    #[cfg(feature = "account-flows")]
    pub(crate) async fn prove_address_in(&self, held: &mut Held<'_>) -> Result<()> {
        let (id, at) = (held.account().id(), held.locked_at());
        rows::set_proven(&held.auth().transaction(), id, at).await?;
        let account = held.account_mut();
        account.standing = EmailStanding::Proven { at };
        account.registration_expires_at = None;
        Ok(())
    }

    /// Stores a stronger hash of the password that just passed
    /// ([`VerifiedCredential::needs_rehash`](crate::VerifiedCredential::needs_rehash)), in one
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
    /// [`AccountStoreError::CorruptRow`] or [`AccountStoreError::Database`].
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
    /// of [`CredentialVerifier::verify`](crate::CredentialVerifier::verify). An account that may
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
    #[cfg(feature = "account-flows")]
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
    async fn hold<'t>(
        &self,
        auth: AuthTxn<'t, Open, NoAccount>,
        id: AccountId,
    ) -> Result<Option<Held<'t>>> {
        Ok(rows::lock(&auth.transaction(), &self.clock, id)
            .await?
            .map(|(account, now)| Held::new(auth.account_locked(id), account, now)))
    }

    /// The account `id`, locked, if it may sign in and its sessions still are of `version`.
    async fn hold_signed_in<'t>(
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

/// The session row of `session`, locked after the account's lock, if it is a live browser
/// session of `account` at `now`: not revoked, not expired, of the account's current version. A
/// bearer session (a launcher's) never acts as one.
async fn live_row(
    txn: &impl aster_forge_db::transaction::InTransaction,
    account: &Account,
    now: DateTime<Utc>,
    session: &super::proof::ProvenSession,
) -> Result<Option<super::sessions::entity::Model>> {
    let aster_forge_db::lock::LockedOne::Found(row) =
        super::sessions::rows::lock(txn, &session.session).await?
    else {
        return Ok(None);
    };
    let row = row.into_row();
    let browser = super::sessions::rows::credential_of(&row.kind)
        == Some(super::sessions::SessionCredential::Browser);
    Ok((browser && super::sessions::rows::is_live(&row, account, now)).then_some(row))
}

/// Whether the sign-in lies within [`RECENT_SIGN_IN`] of `now`, either way: another instance's
/// clock may run ahead of this one's by as much, and a sign-in further in the future is not
/// recent. The window ends at `signed_in_at + RECENT_SIGN_IN` on this clock in every case, so a
/// sign-in stamped by a clock that runs ahead stays recent for up to twice `RECENT_SIGN_IN` of
/// real time.
fn is_recent(signed_in_at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    now.signed_duration_since(signed_in_at)
        .abs()
        .to_std()
        .is_ok_and(|age| age <= RECENT_SIGN_IN)
}
