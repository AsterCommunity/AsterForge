//! Registration: [`AccountFlows::register_in`], the one way a registration creates its account,
//! and the one mail it queues after the commit, the same for a free address and a taken one.

use aster_forge_utils::url::{PublicOrigin, RequestOrigin};
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::login::LoginIdentifier;
use aster_forge_validation::identity::username::Username;

use super::AccountFlows;
use super::error::{FlowError, RequestRefused};
use super::hooks::{AccountHooks, MailFlow};
use super::policy::PasswordSignIn;
use super::queue::Target;
use crate::AuthTxn;
use crate::accounts::lifecycle::{
    self, Decision, Effects, Event, Live, Reason, Standing, State, Write,
};
use crate::accounts::{AccountStore, CreatedRow, NewRow, NewlyCreated, RowStanding};
use crate::credentials::NewPasswordHash;
use crate::sign_in::FirstFactor;
use crate::stage::{NoAccount, Open};

/// The standing a registration creates its account with: an address is proven by its owner,
/// never by the code that creates the account. An account someone else creates (an
/// administrator's [`AccountFlows::create_account_in`]; an invitation's acceptance, #683) is
/// assumed.
///
/// ```compile_fail,E0599
/// let _ = aster_forge_auth::flows::NewStanding::Proven;
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NewStanding {
    /// The account waits for its activation mail and cannot sign in before; its registration
    /// window is the policy's at the registration ([`super::FlowPolicy::with_registration_window`]).
    AwaitingActivation,
    /// The account can sign in at once (activation is off, or the instance's first account).
    Assumed,
}

/// A registration for [`AccountFlows::register_in`]. The store generates the account's id and
/// public id. `Debug` hides the address and the hash.
#[derive(Clone, Copy, Debug)]
pub struct NewRegistration<'a> {
    /// The username, unique among all accounts that ever existed.
    pub username: &'a Username,
    /// The address, unique among live accounts.
    pub email: &'a NormalizedEmail,
    /// The password the registrant chose, checked and hashed by
    /// [`CredentialVerifier::hash_new_password`](crate::credentials::CredentialVerifier::hash_new_password).
    pub password: &'a NewPasswordHash,
    /// Whether the account waits for activation.
    pub standing: NewStanding,
    /// The request's origin, from the client-address middleware: an account awaiting activation
    /// gets its activation link on the public origin it names (else the first). A registration
    /// awaiting activation needs one whether the address is free or taken (the taken address's
    /// notice carries no link), so the two answer alike.
    pub request: &'a RequestOrigin,
}

/// What [`AccountFlows::register_in`] did.
#[derive(Debug)]
#[must_use]
pub enum Registration<'t> {
    /// The new account, locked: write the product's own rows of it with `created.auth()`, then
    /// go on as [`AfterRegistration`] says.
    Created {
        /// The new account.
        created: NewlyCreated<'t>,
        /// Its activation mail, or its first factor.
        then: AfterRegistration,
    },
    /// Awaiting activation, and a live account has the address: the name is held as a
    /// registration with a free address holds it, and the notice to the address's owner is
    /// named. Answer it exactly as [`Self::Created`] with a mail ("check your mail"), and queue
    /// the notice after the commit.
    AddressTaken(RegistrationMail),
    /// Assumed, and a live account has the address: nothing but the name's claim was written.
    /// Answer "already in use" (without activation the address is not hidden).
    EmailTaken,
    /// An account, live or deleted, has the username, or a registration holds it. Nothing but
    /// the claim's placeholder was written.
    UsernameTaken,
}

/// What follows a registration that created its account, as the account's lifecycle state
/// says: whether it may sign in at once.
#[derive(Debug)]
#[must_use]
pub enum AfterRegistration {
    /// It awaits activation: answer "check your mail" and queue the mail after the commit
    /// ([`AccountFlows::queue_registration_mail`]; its refusal says the mail was not queued, not
    /// that the registration failed).
    Activation(RegistrationMail),
    /// It may sign in at once (assumed): the password it registered with as a first factor, as a
    /// password sign-in would give, without a second hash. After the commit, sign in with it
    /// (`AccountStore::lock_first_factor`, then the second factor) in a new transaction.
    ///
    /// **Valid only once the registration's transaction committed.** Return it from the
    /// transaction's result, never keep it from an attempt that rolled back (an error, a retried
    /// deadlock): the factor names the account by its id and session version, and `SQLite` gives
    /// a rolled-back insert's id to the next account, at the same version, so a kept factor
    /// would sign that account in.
    SignIn(FirstFactor),
}

/// The mail a registration queues once its transaction committed: the new account's activation
/// mail, or the notice to the owner of the address it tried. Both answer alike ("check your
/// mail"); queue it with [`AccountFlows::queue_registration_mail`]. `Debug` shows neither the
/// account nor the address.
#[must_use = "queue it after the commit with `AccountFlows::queue_registration_mail`"]
pub struct RegistrationMail {
    flow: MailFlow,
    target: Target,
    origin: PublicOrigin,
}

impl std::fmt::Debug for RegistrationMail {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RegistrationMail")
            .finish_non_exhaustive()
    }
}

impl<H: AccountHooks> AccountFlows<H> {
    /// Registers `new` in the product's transaction (`auth`, before any other statement but the
    /// product's own earlier locks), the one way a registration creates its account: it claims the
    /// username and inserts the account through the store's one writer, as
    /// [`Self::create_account_in`] does, with the standing the product chose. Awaiting activation,
    /// the account gets the policy's registration window as it is now
    /// ([`super::FlowPolicy::with_registration_window`]): it ends one window after the claim
    /// ([`registration_expires_at`]), and the name is held until the same end. A registration with
    /// a taken address awaiting activation holds the name until the same end too (one write, where
    /// a registration with a free address writes its account), so registering the name again
    /// answers "username taken" in both cases until `delete_unactivated` frees it.
    ///
    /// One `register_in` per transaction, like every creation: end the transaction promptly after a
    /// taken name or address, and try another candidate in a new one. Run it under the policy's
    /// delivery deadline: with a taken address, the insert reads the owner's account with a shared
    /// lock until this transaction ends, which the removal of an account past its window waits for.
    ///
    /// The one way to hold a registration's name and to name its activation mail: the account
    /// store's hold is crate-private.
    ///
    /// ```compile_fail,E0624
    /// let _ = aster_forge_auth::accounts::AccountStore::hold_in;
    /// ```
    ///
    /// # Errors
    ///
    /// [`FlowError::Disabled`] while password sign-in is off, before anything is written: there
    /// is no local registration then (activating takes the password, D1).
    /// [`FlowError::NoPublicOrigin`] for a registration awaiting activation while no public
    /// origin is configured, whether the address is free or taken, before anything is written.
    /// [`FlowError::Accounts`] when the claim, the insert or the hold failed.
    /// [`FlowError::LifecycleMismatch`] when the account store answers a taken address awaiting
    /// activation without its window's end (a bug in Forge). Return any of them, so the
    /// transaction rolls back.
    ///
    /// [`registration_expires_at`]: crate::accounts::Account::registration_expires_at
    pub async fn register_in<'t>(
        &self,
        auth: AuthTxn<'t, Open, NoAccount>,
        new: NewRegistration<'_>,
    ) -> Result<Registration<'t>, FlowError<H::Error>> {
        let policy = self.inner.policy();
        let mut event = Event::Register {
            awaits_activation: new.standing == NewStanding::AwaitingActivation,
            password_sign_in: policy.password_sign_in() == PasswordSignIn::Enabled,
        };
        let mut transition = match lifecycle::next(State::Absent, &mut event) {
            Decision::Next(transition) => transition,
            Decision::Refused(refusal) if refusal.reason == Reason::PasswordSignInOff => {
                return Err(FlowError::Disabled);
            }
            Decision::Refused(_) | Decision::Need(_) => return Err(FlowError::LifecycleMismatch),
        };
        // The registration's one effect is the insert, the row as `next` decided it.
        let &[
            Write::Create {
                standing,
                must_change_password,
                status,
            },
        ] = transition.effects.writes.as_slice()
        else {
            return Err(FlowError::LifecycleMismatch);
        };
        transition.effects.writes.clear();
        if transition.effects != Effects::default() {
            return Err(FlowError::LifecycleMismatch);
        }
        // Refused alike whether the address is free or taken, before anything is written.
        let (standing, origin) = match standing {
            Standing::AwaitingActivation(_) => (
                RowStanding::AwaitingActivation(policy.registration_window()),
                Some(policy.link_origin(new.request)?),
            ),
            Standing::Assumed => (RowStanding::Assumed, None),
            Standing::Unchecked | Standing::Proven => return Err(FlowError::LifecycleMismatch),
        };
        let row = NewRow {
            username: new.username,
            email: new.email,
            password: Some(new.password.hash()),
            standing,
            must_change_password,
            status,
        };
        Ok(match self.inner.accounts.create_row(auth, row).await? {
            CreatedRow::Held(created) => {
                let account = created.account();
                // The insert left the account as `next` decided, as every creation checks.
                if transition.state != State::Live(Live::of(account, created.locked_at())) {
                    return Err(FlowError::LifecycleMismatch);
                }
                // The origin is the awaiting-activation arm's: such an account waits for its mail.
                let then = match origin {
                    Some(origin) => AfterRegistration::Activation(RegistrationMail {
                        flow: MailFlow::Activation,
                        target: Target::Account(account.id()),
                        origin,
                    }),
                    None => AfterRegistration::SignIn(FirstFactor::established(account)),
                };
                Registration::Created { created, then }
            }
            CreatedRow::UsernameTaken(_) => Registration::UsernameTaken,
            CreatedRow::EmailTaken {
                taken,
                registration_ends,
            } => match origin {
                // Awaiting activation: the name is held until the account's window would end,
                // which the store gives for that standing.
                Some(origin) => {
                    let until = registration_ends.ok_or(FlowError::LifecycleMismatch)?;
                    AccountStore::hold_in(&taken, new.username.as_str(), until).await?;
                    Registration::AddressTaken(RegistrationMail {
                        flow: MailFlow::AddressTaken,
                        target: Target::Login(LoginIdentifier::Email(new.email.clone())),
                        origin,
                    })
                }
                None => Registration::EmailTaken,
            },
        })
    }

    /// Queues a registration's mail, after its transaction committed: no database work, no
    /// `await`, and no database answer, so a free address and a taken one are answered alike.
    ///
    /// # Errors
    ///
    /// [`RequestRefused::WorkerStopped`] when no worker runs and [`RequestRefused::Full`] when
    /// the queue is full: the mail was not queued (it is logged once per episode, counted like
    /// any refused request). The registration itself committed: answer the request as it
    /// would have been answered; the account waits for "send the activation mail again" within
    /// its window, and the owner of a taken address is not told.
    pub fn queue_registration_mail(
        &self,
        mail: RegistrationMail,
        context: H::Context,
    ) -> Result<(), RequestRefused> {
        self.enqueue(mail.flow, mail.target, mail.origin, context)
    }
}
