//! The session store through the public API, on every backend (`SQLite` always; `PostgreSQL` and
//! `MySQL` with `database-container-tests`), over the account table its rows reference.
//!
//! - **Browser sessions**: the signer and verifier agree at startup; an issued session is live
//!   until it ends; refresh rotates on the row with one grace window; revokes end one, the others
//!   or this one; the cleanup deletes only what ended, with the product's extras.
//! - **Bearer sessions** (a launcher's): live until they end, rotated in place with a fence,
//!   capped per account, revoked apart from browser sessions.
//! - **Counts** per kind: what `live` and `bearer` accept, each once.

// Its container connections serve the concurrency tests, on `PostgreSQL` and `MySQL` only.
#[cfg_attr(
    not(feature = "database-container-tests"),
    expect(
        dead_code,
        reason = "the shared support module serves the other store targets too"
    )
)]
mod database_support;
#[expect(
    dead_code,
    reason = "the shared support module serves the accounts target too"
)]
mod kernel_support;

use std::sync::Arc;

#[cfg(feature = "database-container-tests")]
use aster_forge_db::ExecuteSql as _;

use aster_forge_auth::accounts::{Account, AccountLock, AccountStore, AccountStoreError};
use aster_forge_auth::sessions::SessionLock;
use aster_forge_auth::sessions::{Recency, Revocation, SessionProof, SessionTokens, Sessions};
use aster_forge_auth::sign_in::SignInLock;
use aster_forge_auth::sign_in::{
    FirstFactor, NoSecondFactors, PasskeyVerification, SecondFactorInput,
};
use aster_forge_auth::tokens::{
    JwtAlgorithm, JwtKey, JwtLeeway, JwtVerifier, Restriction, TokenLifetime,
};
use aster_forge_auth::{AccountId, AuthConnection, SessionId};
use aster_forge_db::schema::ForgeStore as _;
use aster_forge_db::transaction::with_transaction;
use aster_forge_utils::time::ManualClock;
use database_support::Backend;
#[cfg(feature = "database-container-tests")]
use database_support::independent_connections;
use sea_orm::{DatabaseBackend, DatabaseConnection};
use sea_orm_migration::prelude::*;

use kernel_support::*;

async fn contract(backend: Backend) {
    a_session_is_live_until_it_ends(backend).await;
    refresh_rotates_with_one_grace_window(backend).await;
    a_clock_behind_the_rotation_is_inside_the_window(backend).await;
    revokes_end_one_the_others_or_this_one(backend).await;
    the_cleanup_deletes_only_what_ended(backend).await;
    a_bearer_session_is_live_until_it_ends(backend).await;
    a_rotation_replaces_the_token_once(backend).await;
    the_cap_revokes_the_oldest_bearer_sessions(backend).await;
    bearer_and_browser_sessions_end_apart(backend).await;
    a_restricted_account_gets_no_bearer_session(backend).await;
    #[cfg(feature = "test-support")]
    a_refresh_during_the_cleanup_survives_clock_skew(backend).await;
    extras_go_with_their_session(backend).await;
    the_count_is_what_live_accepts(backend).await;
    browser::the_session_cookies_are_forges_on_both_transports(backend).await;
    browser::a_cookie_request_needs_its_source_and_token(backend).await;
    browser::a_refresh_reads_only_the_cookie(backend).await;
    browser::the_browser_answers_carry_the_account_and_restriction(backend).await;
    browser::the_cookies_need_a_checked_source(backend).await;
    browser::sign_out_revokes_with_an_expired_access_token(backend).await;
    browser::sign_out_revokes_the_live_access_cookies_session(backend).await;
    browser::a_sign_out_needs_the_sessions_own_subject_and_a_database(backend).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_sessions() {
    contract(Backend::Sqlite).await;
}

/// Everything a `PostgreSQL` or `MySQL` server runs: the contract, then the tests that need row
/// locks a second connection can see.
#[cfg(feature = "database-container-tests")]
async fn on_a_server(backend: Backend) {
    contract(backend).await;
    concurrent_refreshes_get_one_pair(backend).await;
    the_cleanup_and_a_bump_never_wait_for_each_other(backend).await;
    a_cleanup_batch_holds_no_other_accounts_sessions(backend).await;
    a_revocation_holds_no_other_accounts_sessions(backend).await;
    concurrent_rotations_get_one_token(backend).await;
    another_accounts_token_is_never_locked(backend).await;
}

// Boxed: in a debug build these futures are larger than a test thread's 2 MiB stack holds once
// the test pins them on it.
#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_sessions() {
    Box::pin(on_a_server(Backend::Postgres)).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_sessions() {
    Box::pin(on_a_server(Backend::MySql)).await;
}

#[path = "sessions/bearer.rs"]
mod bearer;
#[path = "sessions/browser.rs"]
mod browser;
#[path = "sessions/count.rs"]
mod count;
#[path = "sessions/store.rs"]
mod store;

use bearer::{
    a_bearer_session_is_live_until_it_ends, a_restricted_account_gets_no_bearer_session,
    a_rotation_replaces_the_token_once, bearer_and_browser_sessions_end_apart,
    the_cap_revokes_the_oldest_bearer_sessions,
};
#[cfg(feature = "database-container-tests")]
use bearer::{another_accounts_token_is_never_locked, concurrent_rotations_get_one_token};
use count::the_count_is_what_live_accepts;
#[cfg(feature = "test-support")]
use store::a_refresh_during_the_cleanup_survives_clock_skew;
#[cfg(feature = "database-container-tests")]
use store::{
    a_cleanup_batch_holds_no_other_accounts_sessions,
    a_revocation_holds_no_other_accounts_sessions, concurrent_refreshes_get_one_pair,
    the_cleanup_and_a_bump_never_wait_for_each_other,
};
use store::{
    a_clock_behind_the_rotation_is_inside_the_window, a_session_is_live_until_it_ends,
    extras_go_with_their_session, refresh_rotates_with_one_grace_window,
    revokes_end_one_the_others_or_this_one, the_cleanup_deletes_only_what_ended,
};
