//! Accounts and their sessions in Forge-owned tables (feature `accounts`): who may sign in, with
//! which address and password, every session they have, and the first lock of every auth write.
//!
//! [`AccountStore`] owns `aster_forge_auth_accounts` and [`Sessions`] `aster_forge_auth_sessions`
//! (domain [`ACCOUNTS_DOMAIN`](crate::ACCOUNTS_DOMAIN)). Products keep everything else about a
//! user (role, quota, display name) in a profile table of their own whose key references the
//! account's `id`, and their per-session extras (address, user agent, last seen) in a table keyed
//! by the session's `sid`.
//!
//! - **Look up outside, lock first inside.** Find an account (`find_*_in`) before the transaction;
//!   inside it, the store's lock is the first statement, and the decision is made on the row it
//!   returns ([`Held::account`]). On `MySQL` an earlier plain read would fix the transaction's
//!   snapshot, and later plain reads would not see what committed while it waited for the lock.
//! - **A first factor is not a session.** [`FirstFactor`] (password, passkey) starts a sign-in
//!   only; everything a signed-in user does takes a [`SessionProof`], built only from the live
//!   session [`Sessions::live`] finds for the request's access token, which a refresh token, a
//!   revoked or expired session, an ended version or a restricted session never gives.
//! - **Only the kernel writes sessions.** [`Sessions::issue_in`] takes the [`SignedIn`]; the
//!   refresh rotates on the session row ([`Sessions::refresh`], [`REFRESH_REUSE_GRACE`]); a
//!   version bump revokes every live session, and [`Sessions`] revokes one, the others or this one.
//!   The locks read the session row again ([`SessionLock::Held`] gives the [`HeldSession`], the
//!   lock with its live session, that the product's inserts of anything that gives access take),
//!   and recency is judged on its sign-in time.
//! - **The second factor is the kernel's.** The account's lock gives a [`PendingSignIn`] that signs
//!   nobody in; only the second-factor step under the same lock makes a [`SignedIn`]
//!   (`MfaStore::second_factor_in` with feature `mfa`, or [`NoSecondFactors`] for a product without
//!   second factors). An account with TOTP needs a code or a recovery code, whatever the first
//!   factor, except a passkey asserted with user verification ([`PasskeyVerification`]), which
//!   counts as both. Forge does not verify `WebAuthn` assertions (#529): the product does. An
//!   instance's email-code requirement is the product's to enforce until Forge has email codes.
//! - **Accounts are marked deleted, never removed.** Ids, public ids and usernames are not reused.
//!   Every lookup and lock here sees live accounts only; [`AccountStore::any_ever_in`] is the one
//!   read that counts the others. One exception (feature `account-flows`): an account a
//!   registration created that never activated within its [`RegistrationWindow`]
//!   ([`Account::registration_expires_at`]) is removed for good
//!   (`AccountFlows::delete_unactivated`), and its username and address are free again; it never
//!   signed in, so its public id was never handed out. Imported accounts are never removed so.
//!
//! Every transaction that writes runs on `aster_forge_db`'s retrying boundaries over an
//! [`AuthConnection`](crate::AuthConnection). Issuing a session:
//!
//! ```ignore
//! let SignInLock::Pending(pending) = accounts.lock_first_factor(txn, &first_factor).await? else {
//!     return Ok(SignIn::Refused);
//! };
//! // The product's own flow row, if it has one: `pending.advance::<Flow>()`, `.auth()`.
//! let signed_in = match mfa.second_factor_in(pending.advance(), input, &budget).await? {
//!     SignInDecision::Completed(signed_in) => signed_in,
//!     // A pending sign-in started: send its token in a `__Host-` cookie and ask for the code.
//!     SignInDecision::SecondFactorNeeded(pending) => return Ok(SignIn::AskForTheCode(pending)),
//!     SignInDecision::Rejected => return Ok(SignIn::WrongCode),
//!     SignInDecision::Limited { retry_after } => return Ok(SignIn::Limited(retry_after)),
//! };
//! let (held, issued) = sessions.issue_in(signed_in, lifetimes).await?;
//! insert_session_extras(&held.auth().transaction(), issued.session(), ..).await?;
//! ```
//!
//! The second request continues the pending sign-in from its token alone: looked up outside, the
//! account locked first inside.
//!
//! ```ignore
//! // `Sessions` finds it on its connection, before the transaction:
//! let Some(found) = sessions.find_pending(&cookie_token).await? else { return Ok(SignIn::Again) };
//! // `AccountStore` locks the account, then the row, as the transaction's first statements:
//! let ContinuedLock::Pending(pending) = accounts.continue_sign_in(txn, &found).await? else {
//!     return Ok(SignIn::Again);
//! };
//! let return_path = read_sign_in_extras(&pending.auth().transaction(), pending.pending_id()).await?;
//! let decision = mfa.second_factor_in(pending.advance(), SecondFactorInput::Totp(&code), &budget).await?;
//! ```
//!
//! Anything that gives access (a passkey, an app password, a share) is inserted under the
//! account's lock as well, or an insert authorised before a password reset lands after it:
//!
//! ```ignore
//! let SessionLock::Held(held) = accounts.lock_session(txn, &session, Recency::Recent).await? else {
//!     return Ok(AddPasskey::SignInAgain);
//! };
//! insert_passkey(&held, ..).await?; // the product's repository takes the held session
//! ```

mod error;
mod held;
mod holds;
#[cfg(feature = "migrations")]
pub mod import;
mod list;
#[cfg(feature = "migrations")]
mod migrations;
mod model;
mod pending;
mod proof;
mod rows;
mod sessions;
mod sign_in;
mod store;
#[cfg(feature = "account-flows")]
mod unactivated;

pub use crate::setting::{RegistrationWindow, RegistrationWindowBounds};
pub use error::AccountStoreError;
pub use held::{
    AccountLock, Actor, AdminHeld, AdminLock, ContinuedLock, Created, DeletedHeld, DeletedLock,
    Held, HeldSession, HoldsAccount, NewlyCreated, ReverifyLock, SessionLock, SignInLock,
    TakenAddress,
};
pub use list::{
    AccountCursor, AccountFilter, AccountLabel, AccountOrder, AccountPage, AccountPageQuery,
    AccountScope, AccountSearch, AccountSortKey, AccountSortValue, AccountsRead, DeletedCursor,
    DeletedPage, PAGE_LIMIT_MAX, SEARCH_TERM_MAX_BYTES, StandingKind, UnreadableAccount,
};
#[cfg(feature = "migrations")]
pub use migrations::migrations;
pub use model::{
    Account, AccountStatus, DeletedAccount, EmailStanding, LoginAccount, NewAccount, NewStanding,
};
#[cfg(feature = "mfa")]
pub use pending::PendingToken;
pub use pending::{PENDING_SIGN_IN_LIFETIME, PENDING_SIGN_INS_KEPT, PendingLookup};
pub use proof::{
    AccessReviewProof, FirstFactor, PasskeyVerification, PasswordChangeProof, RECENT_SIGN_IN,
    Recency, SessionKind, SessionProof, SessionProofError,
};
pub use sessions::{
    BearerIssue, BearerRequest, BearerToken, CatalogName, ForeignKeyAction, IssuedBearer,
    IssuedSession, LiveRequest, REFRESH_REUSE_GRACE, Refresh, RefreshRefusal, SessionCredential,
    SessionInfo, SessionTokens, SessionTokensError, Sessions, SessionsConnectError,
};
#[cfg(feature = "mfa")]
pub(crate) use sign_in::purpose::Plan;
pub use sign_in::{
    Continued, InPlace, NewSession, NoSecondFactors, NoSecondFactorsError, PendingSignIn,
    Reverified, ReverifyInput, SecondFactorInput, SignInPurpose, SignedIn,
};
pub use store::AccountStore;
