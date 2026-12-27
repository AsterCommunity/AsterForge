//! The account flows that mail (feature `accounts`): a password reset, registration's
//! activation mail (or the notice to the owner of a taken address) and the activation mail asked
//! for again, answered at once and delivered by a worker; the activation itself, and the reset's
//! confirmation.
//!
//! - **The request path does no database work.** [`AccountFlows::request_password_reset`],
//!   [`AccountFlows::request_activation`] and [`AccountFlows::queue_registration_mail`] queue the
//!   request and return, the same for every address, known or not; they are not `async`. Answer
//!   every accepted request alike ("if the account exists, a mail is on its way").
//! - **The worker decides, in one transaction per request.** [`DeferredMailWorker::run`] looks
//!   the account up, locks it, checks its state, asks the product ([`AccountHooks`]) for its
//!   profile and admission, takes the flow's allowance (for a new link or for the live one
//!   mailed again), and writes the mail to the outbox and the
//!   entry to the audit log, both composed by the product: all of it, or none, within
//!   the policy's [`DeliveryDeadline`].
//! - **What can be lost, and what that costs.** A request refused because the queue was full
//!   ([`RequestRefused::Full`]), one dropped after three retries, another error or the deadline,
//!   and those waiting when the process is killed: none of them wrote anything or took any
//!   allowance, and the user asks again. A registration's mail is queued after its transaction
//!   committed and answers whether it was queued ([`RequestRefused::WorkerStopped`] or
//!   [`RequestRefused::Full`] say it was not): when an activation mail is lost (a refused
//!   enqueue, a crash before the delivery), the account awaits activation without its mail, and
//!   "send the activation mail again" recovers it within the window; a lost taken-address notice
//!   is not sent again.
//!
//! | State of the account | Password reset | Activation mail |
//! |---|---|---|
//! | none, deleted, or no longer named so | nothing | nothing |
//! | awaiting activation, within its window | mailed | mailed |
//! | awaiting activation, its window passed (awaiting removal) | nothing | nothing |
//! | unchecked, assumed, proven | mailed | nothing |
//! | disabled | nothing | nothing |
//! | no profile, not admitted, allowance used up | nothing | nothing |
//! | password sign-in off | refused at once ([`RequestRefused::Disabled`]) | refused at once |
//!
//! Registration and activation (D1: activating takes the password):
//!
//! - **Registering with activation on** answers alike whether the address is free or taken, and
//!   both transactions have the same shape. [`AccountFlows::register_in`] first claims the
//!   username (one upsert); then, with the address free, it inserts the account with the
//!   policy's registration window and names its activation mail, and the product writes its
//!   profile row; with the address taken ([`Registration::AddressTaken`]), it holds the username
//!   for the same window (one update) and names the notice. After the commit,
//!   [`AccountFlows::queue_registration_mail`] queues it, and the worker writes the link, the
//!   allowance, the mail and the audit, or the notice within its own allowance
//!   ([`ADDRESS_TAKEN_NOTICE`], by address, never using up the owner's activation mail).
//!   Registering the name again answers "username taken" either way: both registrations hold the
//!   name until their window ends (one registration window after the claim; activation links end
//!   with it), and [`AccountFlows::delete_unactivated`] frees it only by deleting the expired
//!   hold, in one order for both, removing the account that never activated in the same
//!   transaction.
//!   What may still tell them apart: one small write against another (an account insert, a
//!   hold's update) may differ in timing. A taken username is answered at once.
//! - **Activating:** [`AccountFlows::confirm_activation`] takes the link and the password. A dead
//!   link is refused without a hash; the password passes the product's verifier with its
//!   backoff; under the account's lock the account must still await activation, be active,
//!   have the link's address and its session version; the product admits it. Then the address
//!   is proven and the answer is a first factor for the sign-in.
//! - **Password sign-in off:** there is no local registration ([`FlowError::Disabled`]) and no
//!   resend; a link mailed before still activates with the password
//!   ([`Activation::ActivatedSignInAnotherWay`]). An instance that signs in through providers
//!   only creates its accounts through them, which prove the address by their own mail.
//!
//! The password reset by its link (§3.3):
//!
//! - **Before the form:** [`AccountFlows::preview_password_reset`] makes the confirmation's
//!   checks on a plain read and says whether the reset keeps the account's passkeys, linked
//!   logins and app passwords ([`ResetPreview::KeepsCredentials`]: the address is proven) or
//!   removes them ([`ResetPreview::RemovesCredentials`]); the page says so before the new password
//!   is set.
//! - **Confirming:** [`AccountFlows::confirm_password_reset`] is the one way a reset link sets a
//!   password. A dead link, or one the account no longer takes, is refused without a hash; under
//!   the account's lock it is checked again, password sign-in included (read from the policy
//!   now: a link mailed before it was switched off stops working at once, and works again once
//!   it is back on, while live). Then the address is proven (an account awaiting activation
//!   inside its window leaves it: the removal then leaves it alone), the session version moves,
//!   and the access review is due: the account's next sessions are restricted to
//!   `Restriction::ReviewAccess`, bearer sessions refused, until the owner finishes the review
//!   in that session ([`AccountFlows::finish_access_review`]: the session goes on unrestricted,
//!   every other one ends). The link is consumed, and every other link and
//!   code of the account deleted: nothing issued before the reset (an email change awaiting
//!   confirmation, say) works after it. Last, an account whose address is neither proven nor
//!   assumed loses what gives access without a sign-in
//!   ([`AccountHooks::remove_credentials_in`]); second factors stay.
//!
//! | State of the account at the confirmation | Answer | Written |
//! |---|---|---|
//! | proven, assumed | [`PasswordReset::Reset`] | password, version, review due, link spent, the account's other links and codes deleted, allowance cleared, notice, audit |
//! | awaiting activation inside its window, unchecked | [`PasswordReset::Reset`], credentials removed | the same, the product's credentials removed, the address proven |
//! | awaiting activation past its window, disabled, another address, password sign-in off | [`PasswordReset::LinkNotValid`] | nothing |
//! | no profile, not admitted (under the lock) | [`PasswordReset::LinkNotValid`] | the refusal's audit |
//! | dead, malformed or spent link | [`PasswordReset::LinkNotValid`] | nothing, no hash |
//!
//! Administration (§3.7): [`AccountFlows::administer_in`] makes a batch of [`AdminChange`]s (a
//! product's multi-field update, say) under the administrator's lock
//! (`AccountStore::lock_for_admin`), in the product's transaction, all or nothing: the product's
//! [`AccountHooks::may_administer_in`] decides each change first ([`AdminRequest::Change`]; a
//! refusal is only audited), every check runs before any write, and Forge then writes the account
//! in a fixed order, moves the session version once, and ends what the changes end:
//!
//! | Change | Writes | Ends | Mail |
//! |---|---|---|---|
//! | [`AdminChange::PasswordChange`] `(Required)` | a password change due | every session; new ones restricted to the change | none |
//! | [`AdminChange::PasswordChange`] `(Waived)` | no change due (none due: nothing to do) | every session; new ones not restricted to the change (a due access review still restricts them) | none |
//! | [`AdminChange::TemporaryPassword`] | the hash, a change due | every session, the reset links, with [`OtherWaysIn::Remove`] the product's credentials | "password changed" |
//! | [`AdminChange::Status`] | the status | every session; disabling, the reset links | none |
//! | [`AdminChange::EndSessions`] | nothing | every session | none |
//! | [`AdminChange::Activate`] | awaiting activation → assumed, the window ended | nothing | none |
//! | [`AdminChange::Prove`] | the address proven now, `email_proven_at` stamped (any standing; one awaiting activation leaves its wait and window) | nothing | none |
//! | [`AdminChange::Unprove`] | proven → unchecked, the time of the proof cleared | every session, the reset and email-change links | none |
//! | [`AdminChange::RemoveSecondFactor`] | the second factors ([`SecondFactors`]) | every session | "second factor removed" |
//! | [`AdminChange::Rename`] | the username, claimed as a registration claims it | nothing | none |
//!
//! An administrator, or the server's command line, creates an account with
//! [`AccountFlows::create_account_in`]: refused while password sign-in is off, the actor judged
//! under its lock, the product's [`AccountHooks::may_administer_in`] asked
//! ([`AdminRequest::Create`]), audited. Issuing an invitation asks it too
//! (`AdminRequest::Invite`, feature `invitations`).
//!
//! ```ignore
//! let stores = FlowStores::connect(
//!     &ready,
//!     TokenKeys::derive(&master_key),
//!     CooldownKey::derive(&master_key),
//!     runtime_id, // the process's, as the outbox dispatcher's
//!     &audit_store, // the one the product's `AuditWriter` was built on
//!     SecondFactors::Mfa(mfa_store), // or SecondFactors::None(NoSecondFactors::connect(&ready).await?)
//! )?;
//! // The wakeup the product's `MailOutboxConsumer` was built with.
//! let (flows, worker) =
//!     AccountFlows::new(stores, credentials, hooks, policy, mail_wakeup.clone(), task_queue.clone());
//! // The account purge a deletion queues, on the product's consumers.
//! let consumers = task_queue
//!     .consumers(run_config, lane_settings)
//!     .lane(TaskLaneName::MAINTENANCE)
//!     .handler(flows.account_purge());
//! tokio::spawn(worker.run(shutdown_signal()));
//! // In the handler of POST /password/reset/request:
//! match flows.request_password_reset(&body.email, request_info) {
//!     Ok(()) => answer_accepted(),                      // the same for every address
//!     Err(RequestRefused::Disabled) => answer_password_sign_in_off(),
//!     Err(RequestRefused::Malformed) => answer_malformed(),
//!     Err(RequestRefused::WorkerStopped) => answer_unavailable(),
//!     Err(RequestRefused::Full) => answer_unavailable(),
//! }
//!
//! // In the handler of POST /register (with activation on): one transaction, then one mail.
//! // Under the flows' delivery deadline: with a taken address, the insert reads the owner's
//! // account with a shared lock until this transaction ends, which the removal of an account past
//! // its window waits for.
//! let retry = RetryConfig::deadlock().within(delivery_deadline);
//! // The verifier checks its password policy and hashes, outside the transaction.
//! let hash = match credentials.hash_new_password(&body.password).await {
//!     Ok(hash) => hash,
//!     Err(NewPasswordError::Rejected(rejected)) => return answer_password_rejected(rejected),
//!     Err(NewPasswordError::Work(error)) => return Err(error.into()),
//! };
//! enum Registered { CheckYourMail(RegistrationMail), SignIn(FirstFactor), EmailTaken, UsernameTaken }
//! let registered = with_transaction_retrying(&conn, &retry, |Attempt { txn, .. }| Box::pin(async {
//!     let new = NewRegistration {
//!         username: &username,
//!         email: &email,
//!         password: &hash,
//!         standing: NewStanding::AwaitingActivation, // `Assumed` with activation off
//!         // From the client-address middleware (`web::ReqData<RequestOrigin>`), never from
//!         // headers: the activation link points at the configured origin it names, else the
//!         // first.
//!         request: &request_origin,
//!     };
//!     Ok(match flows.register_in(txn, new).await? {
//!         Registration::Created { created, then } => {
//!             insert_profile(&created.auth().transaction(), created.account().id()).await?;
//!             match then {
//!                 AfterRegistration::Activation(mail) => Registered::CheckYourMail(mail),
//!                 AfterRegistration::SignIn(first_factor) => Registered::SignIn(first_factor),
//!             }
//!         }
//!         // Answered as a free address is: "check your mail".
//!         Registration::AddressTaken(notice) => Registered::CheckYourMail(notice),
//!         // An assumed registration's only (activation off): not hidden.
//!         Registration::EmailTaken => Registered::EmailTaken,
//!         Registration::UsernameTaken => Registered::UsernameTaken,
//!     })
//! }), is_retryable).await?;
//! // Committed: only now is the first factor valid (a rolled-back attempt's never leaves it).
//! match registered {
//!     Registered::CheckYourMail(mail) => {
//!         // The account is committed: a refusal (no worker, a full queue) is not the answer's
//!         // failure; the user asks for the mail again from the sign-in page.
//!         let _ = flows.queue_registration_mail(mail, request_info);
//!         answer_check_your_mail()
//!     }
//!     // Assumed: the password it registered with, no second hash (then the second factor).
//!     Registered::SignIn(first_factor) => sign_in_with(first_factor),
//!     Registered::EmailTaken => answer_email_taken(),
//!     Registered::UsernameTaken => answer_username_taken(),
//! }
//!
//! // GET the reset page, before its form; then POST /password/reset/confirm (the verifier's
//! // password policy checks the new password):
//! match flows.preview_password_reset(&query.token).await? {
//!     ResetPreview::KeepsCredentials => reset_form(),
//!     ResetPreview::RemovesCredentials => reset_form_saying_what_goes(),
//!     ResetPreview::LinkNotValid => link_not_valid_page(),
//! }
//! match flows.confirm_password_reset(&body.token, &body.new_password, &request_info).await? {
//!     PasswordReset::Reset(done) => sign_in_with(done.first_factor()), // a review session next
//!     // One stable code, with the policy's bounds for the message.
//!     PasswordReset::PasswordRejected(rejected) => answer_password_rejected(rejected),
//!     PasswordReset::LinkNotValid => answer_link_not_valid(),
//! }
//!
//! // POST /auth/access-review/finish, in the review session (after the review page's own
//! // removals, each in its own request under the same kind of proof):
//! let live = sessions.live(&access_token).await?.ok_or(unauthorized())?;
//! let proof = AccessReviewProof::new(&live)?;
//! // The new pair's cookies need the request's source checked (`BrowserSessions::issue`).
//! let checked = browser.check_source(&request, RequestSourceMode::OptionalWhenPresent)?;
//! match flows.finish_access_review(&sessions, &proof, lifetimes, &request_info).await? {
//!     AccessReviewFinish::Finished(issued) => answer_with(browser.issue(checked, issued)?),
//!     AccessReviewFinish::NothingToDo => answer_nothing_to_do(), // the session goes on as it is
//!     AccessReviewFinish::SignInAgain => answer_sign_in_again(),
//! }
//! ```

use std::sync::{Arc, RwLock};

use aster_forge_audit::AuditLogStore;
use aster_forge_db::schema::{ForgeReady, ForgeStore as _, StoreNotReady};
use aster_forge_mail::MailOutboxStore;
use aster_forge_tasks::{TaskQueue, TaskWakeup};
use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::url::{PublicOrigin, RequestOrigin};
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::login::LoginIdentifier;
use aster_forge_validation::identity::username::UsernamePolicy;
use sea_orm::DatabaseConnection;

use crate::accounts::AccountStore;
use crate::credentials::CredentialVerifier;
use crate::verification::{CooldownKey, CooldownStore, TokenKeys, VerificationTokenStore};

mod access_review;
mod activation;
mod admin;
mod creation;
mod deletion;
mod deliver;
mod email_change;
#[cfg(feature = "mfa")]
mod email_codes;
mod error;
mod execute;
mod hooks;
#[cfg(feature = "invitations")]
mod invitation;
mod link_page;
mod password;
mod policy;
#[cfg(feature = "external")]
mod provider;
mod purge;
mod queue;
mod registration;
mod reset;
mod reverify;
mod unactivated;
mod upkeep;
mod worker;

pub use crate::shared::setting::{
    DeliveryDeadline, DeliveryDeadlineBounds, RegistrationWindow, RegistrationWindowBounds,
};
pub use access_review::AccessReviewFinish;
pub use activation::Activation;
pub use admin::{AdminOutcome, Administered};
pub use deletion::{AccountDeletion, NameRelease};
pub use email_change::{EmailChangeCancel, EmailChangeConfirmation, EmailChangeRequest};
#[cfg(feature = "mfa")]
pub use email_codes::EmailCodeSend;
pub use error::{FlowError, RequestRefused};
#[cfg(feature = "mfa")]
pub use hooks::CodeMail;
#[cfg(feature = "invitations")]
pub use hooks::InvitationMail;
pub use hooks::{
    AccountHooks, AddressNotice, AdminRequest, AuditedAccount, FlowAudit, FlowMail, LinkMail,
    MailFlow, NoticeMail,
};
#[cfg(feature = "external")]
pub use hooks::{ExternalStepMail, IdentityAudit, MethodNotice};
#[cfg(feature = "invitations")]
pub use invitation::{FoundInvitation, InvitationAcceptance, InvitationIssue, InvitationRevoke};
pub use link_page::LinkPage;
pub use password::{PasswordChange, PasswordChangeRequest};
pub use policy::{
    ACTIVATION, ADDRESS_TAKEN_NOTICE, DEFAULT_DELIVERY_DEADLINE, DEFAULT_REGISTRATION_WINDOW,
    EMAIL_CHANGE, FlowPolicy, LinkAllowances, MailPolicies, MailPolicy, PASSWORD_RESET,
    PasswordSignIn,
};
#[cfg(feature = "mfa")]
pub use policy::{EMAIL_CODE, EmailCodePolicy};
#[cfg(feature = "external")]
pub(crate) use provider::{ExternalStep, ProviderAccount, ProviderCreated, ProviderEvidence};
pub use purge::{AccountPurge, AccountPurgeError, AccountPurgePayload, AccountPurged, PurgeStep};
pub use queue::DEFERRED_QUEUE_CAPACITY;
pub use registration::{
    AfterRegistration, NewRegistration, NewStanding, Registration, RegistrationMail,
};
pub use reset::{PasswordReset, ResetDone, ResetPreview};
pub use reverify::ReverifyMethods;
pub use unactivated::Removed;
pub use worker::DeferredMailWorker;

#[cfg(doc)]
use crate::accounts::lifecycle::{AdminChange, OtherWaysIn};
use queue::{Pushed, Queue, Request, Target};

/// The second factors the administration removes ([`AdminChange::RemoveSecondFactor`]): the
/// product's MFA store, or proof that it has none. Both are connected from the same `ForgeReady`
/// and checked at startup, so a product with Forge's second-factor tables cannot pass `None`
/// (`NoSecondFactors::connect` refuses then) and leave them behind.
#[derive(Clone, Debug)]
pub enum SecondFactors {
    /// The product's MFA store (feature `mfa`).
    #[cfg(feature = "mfa")]
    Mfa(crate::mfa::MfaStore),
    /// The product has no second factors.
    None(crate::sign_in::NoSecondFactors),
}

#[cfg(feature = "legacy-recovery-codes")]
impl SecondFactors {
    /// Deletes the account's legacy recovery codes in `txn`; nothing without an MFA store.
    pub(super) async fn delete_legacy_recovery_codes_in(
        &self,
        txn: &crate::AuthTxn<'_, crate::stage::Mfa>,
    ) -> Result<(), crate::mfa::MfaStoreError> {
        match self {
            Self::Mfa(store) => store.delete_legacy_recovery_codes_in(txn).await,
            Self::None(_) => Ok(()),
        }
    }
}

/// The stores the flows write, connected from one `ForgeReady`, so the flows' transactions and
/// every store are on the one database: the accounts, the links, the allowances, the mail
/// outbox and the audit log the deliveries write, and the second factors.
#[derive(Clone, Debug)]
pub struct FlowStores {
    accounts: AccountStore,
    tokens: VerificationTokenStore,
    cooldowns: CooldownStore,
    outbox: MailOutboxStore,
    audit: AuditLogStore,
    second_factors: SecondFactors,
    #[cfg(feature = "external")]
    identities: crate::external::store::ExternalIdentityStore,
}

impl FlowStores {
    /// The account, link, allowance and mail outbox stores of `ready`, with the link keys and the
    /// allowance key ([`TokenKeys::derive`] and
    /// [`CooldownKey::derive`] from the master key, say) and the process's runtime id (the outbox
    /// store's; the flows only insert rows), the process's audit store, the one its
    /// `AuditWriter` was built on, and the product's [`SecondFactors`]. The flows write their
    /// audit rows in their own transactions on `ready`, so they connect that store's handles over
    /// `ready`: the audit tables are checked here, and the rows land in `ready`'s database
    /// whatever `audit` was connected from. Connect `audit` from this same `ready`
    /// (`AuditLogStore::connect(&ready, db_handles)`), so the writer and the flows record
    /// into one database.
    ///
    /// # Errors
    ///
    /// [`StoreNotReady`] when `ready` lacks a store's tables, the audit tables included: extend
    /// the account, verification, mail and audit migration sets. With feature `external`, the
    /// external identity table too (`external::store::migrations`): a deletion and an unproven
    /// reset delete the account's identities.
    pub fn connect(
        ready: &ForgeReady,
        token_keys: TokenKeys,
        cooldown_key: CooldownKey,
        instance: RuntimeId,
        audit: &AuditLogStore,
        second_factors: SecondFactors,
    ) -> Result<Self, StoreNotReady> {
        let accounts = AccountStore::connect(ready, ())?;
        let tokens = VerificationTokenStore::connect(ready, token_keys)?;
        let cooldowns = CooldownStore::connect(ready, cooldown_key)?;
        let outbox = MailOutboxStore::connect(ready, instance)?;
        let audit = AuditLogStore::connect(ready, audit.handles().clone())?;
        // With feature `external`, checked last and kept for the deletion and reset executors
        // (which delete identities in the flows' own transactions) and for `reverify_methods`.
        #[cfg(feature = "external")]
        let identities = crate::external::store::ExternalIdentityStore::connect(ready, ())?;
        Ok(Self {
            accounts,
            tokens,
            cooldowns,
            outbox,
            audit,
            second_factors,
            #[cfg(feature = "external")]
            identities,
        })
    }
}

/// What the request path and the worker share.
pub(crate) struct Inner<H: AccountHooks> {
    credentials: CredentialVerifier<UsernamePolicy>,
    accounts: AccountStore,
    tokens: VerificationTokenStore,
    cooldowns: CooldownStore,
    outbox: MailOutboxStore,
    audit: AuditLogStore,
    second_factors: SecondFactors,
    /// With feature `external`, the linked external identities, read by `reverify_methods`.
    #[cfg(feature = "external")]
    identities: crate::external::store::ExternalIdentityStore,
    /// The outbox consumer's wakeup: notified after a delivery committed its mail.
    mail_wakeup: TaskWakeup,
    /// The product's task queue: a deletion queues the account purge in it.
    tasks: TaskQueue,
    /// Where the purge's reconcile looks next: after this account, or from the first.
    purge_cursor: std::sync::Mutex<Option<crate::AccountId>>,
    hooks: H,
    policy: RwLock<Arc<FlowPolicy>>,
    queue: Queue<H::Context>,
}

impl<H: AccountHooks> Inner<H> {
    /// The database of every store.
    const fn db(&self) -> &DatabaseConnection {
        self.accounts.connection()
    }

    /// The policy as it is now.
    fn policy(&self) -> Arc<FlowPolicy> {
        Arc::clone(
            &self
                .policy
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

/// The account flows that mail a link. Cheap to clone; every clone queues for the one worker.
pub struct AccountFlows<H: AccountHooks> {
    inner: Arc<Inner<H>>,
}

/// What the external sign-in (`crate::external`) uses of the account flows: one set of hooks,
/// stores, policy and outbox wakeup per product.
#[cfg(feature = "external")]
impl<H: AccountHooks> AccountFlows<H> {
    /// The product's hooks.
    pub(crate) fn hooks(&self) -> &H {
        &self.inner.hooks
    }

    /// The database of every store.
    pub(crate) fn db(&self) -> &DatabaseConnection {
        self.inner.db()
    }

    /// The account store.
    pub(crate) fn account_store(&self) -> &AccountStore {
        &self.inner.accounts
    }

    /// The link store.
    pub(crate) fn tokens(&self) -> &VerificationTokenStore {
        &self.inner.tokens
    }

    /// The allowance store.
    pub(crate) fn cooldowns(&self) -> &CooldownStore {
        &self.inner.cooldowns
    }

    /// The outbox consumer's wakeup.
    pub(crate) fn mail_wakeup(&self) -> &TaskWakeup {
        &self.inner.mail_wakeup
    }

    /// The policy as it is now (its username rules, its link origins).
    pub(crate) fn policy(&self) -> Arc<FlowPolicy> {
        self.inner.policy()
    }
}

impl<H: AccountHooks> Clone for AccountFlows<H> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<H: AccountHooks> std::fmt::Debug for AccountFlows<H> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AccountFlows")
            .finish_non_exhaustive()
    }
}

impl<H: AccountHooks> AccountFlows<H> {
    /// The flows over `stores`, checking passwords with `credentials` (the product's one
    /// verifier, with its backoff), and their worker, which the product spawns at once
    /// ([`DeferredMailWorker::run`]); requests are refused until it runs. `mail_wakeup` is the
    /// [`TaskWakeup`] the product's `MailOutboxConsumer` was built with: each transaction that
    /// queues mail holds a `MailOutboxWake` built from it (`MailOutboxWake::new`), and its
    /// effects boundary notifies it once the commit committed or its outcome is unknown, so the
    /// mail is sent at once instead of at the consumer's next poll. `tasks` is the product's task queue: a deletion queues the account purge in it
    /// ([`AccountPurge`], whose handler the product registers on its consumers,
    /// [`Self::account_purge`]); the product wakes it after the deletion commits.
    pub fn new(
        stores: FlowStores,
        credentials: CredentialVerifier<UsernamePolicy>,
        hooks: H,
        policy: FlowPolicy,
        mail_wakeup: TaskWakeup,
        tasks: TaskQueue,
    ) -> (Self, DeferredMailWorker<H>) {
        let inner = Arc::new(Inner {
            credentials,
            accounts: stores.accounts,
            tokens: stores.tokens,
            cooldowns: stores.cooldowns,
            outbox: stores.outbox,
            audit: stores.audit,
            second_factors: stores.second_factors,
            #[cfg(feature = "external")]
            identities: stores.identities,
            mail_wakeup,
            tasks,
            purge_cursor: std::sync::Mutex::new(None),
            hooks,
            policy: RwLock::new(Arc::new(policy)),
            queue: Queue::new(),
        });
        (
            Self {
                inner: Arc::clone(&inner),
            },
            DeferredMailWorker { inner },
        )
    }

    /// Replaces the policy (a configuration reload). Requests queued before are delivered under
    /// the new one (a reset queued before password sign-in was switched off is dropped), except
    /// their link's public origin: fixed at the request, a queued mail keeps it.
    pub fn set_policy(&self, policy: FlowPolicy) {
        *self
            .inner
            .policy
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(policy);
    }

    /// Queues a password reset for `email`: the worker mails a link to the account with that
    /// address, if there is one that may have it, on the public origin `request` names (else the
    /// first), fixed now. No database work, no `await`.
    ///
    /// # Errors
    ///
    /// [`RequestRefused::Disabled`] when password sign-in is off, before the address is read;
    /// [`RequestRefused::NoPublicOrigin`] while no public origin is configured;
    /// [`RequestRefused::Malformed`] for an address that does not parse;
    /// [`RequestRefused::WorkerStopped`] when no worker runs;
    /// [`RequestRefused::Full`] when the deferred queue is full.
    pub fn request_password_reset(
        &self,
        email: &str,
        request: &RequestOrigin,
        context: H::Context,
    ) -> Result<(), RequestRefused> {
        let policy = self.inner.policy();
        if !policy.takes(MailFlow::PasswordReset) {
            return Err(RequestRefused::Disabled);
        }
        let origin = policy.link_origin(request)?;
        #[expect(
            clippy::map_err_ignore,
            reason = "`RequestRefused` is an answer, `Malformed` for any malformed input alike"
        )]
        let email = NormalizedEmail::parse(email).map_err(|_| RequestRefused::Malformed)?;
        self.queue(
            MailFlow::PasswordReset,
            LoginIdentifier::Email(email),
            origin,
            context,
        )
    }

    /// Queues the activation mail again for `identifier` (a username or an address, under the
    /// policy's username rules): the worker mails the activation link to the account it names,
    /// if that account awaits activation, on the public origin `request` names (else the first).
    /// No database work, no `await`.
    ///
    /// # Errors
    ///
    /// As [`Self::request_password_reset`]: with password sign-in off there is no activation
    /// (D1: activating takes the password).
    pub fn request_activation(
        &self,
        identifier: &str,
        request: &RequestOrigin,
        context: H::Context,
    ) -> Result<(), RequestRefused> {
        let policy = self.inner.policy();
        if !policy.takes(MailFlow::Activation) {
            return Err(RequestRefused::Disabled);
        }
        let origin = policy.link_origin(request)?;
        #[expect(
            clippy::map_err_ignore,
            reason = "`RequestRefused` is an answer, `Malformed` for any malformed input alike"
        )]
        let identifier = LoginIdentifier::parse(identifier, policy.usernames())
            .map_err(|_| RequestRefused::Malformed)?;
        self.queue(MailFlow::Activation, identifier, origin, context)
    }

    fn queue(
        &self,
        flow: MailFlow,
        identifier: LoginIdentifier,
        origin: PublicOrigin,
        context: H::Context,
    ) -> Result<(), RequestRefused> {
        self.enqueue(flow, Target::Login(identifier), origin, context)
    }

    /// Pushes a request and logs how it went: [`RequestRefused::WorkerStopped`] when no worker
    /// runs (one ERROR per episode, counted) and [`RequestRefused::Full`] when the queue is full
    /// (one WARN per episode). Either way nothing was queued.
    fn enqueue(
        &self,
        flow: MailFlow,
        target: Target,
        origin: PublicOrigin,
        context: H::Context,
    ) -> Result<(), RequestRefused> {
        let pushed = self.inner.queue.push(Request {
            flow,
            target,
            origin,
            context,
        });
        match pushed {
            Err(stopped) => {
                if stopped.first {
                    aster_forge_logging::error!(
                        flow = flow.as_str(),
                        "account flow requests refused: the deferred mail worker is not running"
                    );
                }
                Err(RequestRefused::WorkerStopped)
            }
            Ok(Pushed::Full { first }) => {
                if first {
                    aster_forge_logging::warn!(
                        flow = flow.as_str(),
                        capacity = DEFERRED_QUEUE_CAPACITY,
                        "account flow queue full: requests are refused"
                    );
                }
                Err(RequestRefused::Full)
            }
            Ok(pushed) => {
                aster_forge_logging::debug!(
                    flow = flow.as_str(),
                    queued = pushed.as_str(),
                    "account flow request queued"
                );
                Ok(())
            }
        }
    }
}
