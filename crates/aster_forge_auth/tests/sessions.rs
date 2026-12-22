//! The session store through the public API, on every backend (`SQLite` always; `PostgreSQL` and
//! `MySQL` with `database-container-tests`), over the account table its rows reference.
//!
//! - **Browser sessions**: the signer and verifier agree at startup; an issued session is live
//!   until it ends; refresh rotates on the row with one grace window; revokes end one, the others
//!   or this one; the cleanup deletes only what ended, with the product's extras.
//! - **Bearer sessions** (a launcher's): live until they end, read by token or by id, rotated in
//!   place with a fence, capped per account, revoked apart from browser sessions.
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

database_support::backend_tests! {
    every: [
        a_session_is_live_until_it_ends,
        refresh_rotates_with_one_grace_window,
        a_clock_behind_the_rotation_is_inside_the_window,
        revokes_end_one_the_others_or_this_one,
        the_cleanup_deletes_only_what_ended,
        a_bearer_session_is_live_until_it_ends,
        a_bearer_session_is_read_by_its_id,
        a_rotation_replaces_the_token_once,
        the_cap_revokes_the_oldest_bearer_sessions,
        the_cap_does_not_age_a_session_rotated_by_a_slow_clock,
        bearer_and_browser_sessions_end_apart,
        a_restricted_account_gets_no_bearer_session,
        #[cfg(feature = "test-support")]
        a_test_support_bearer_session_is_live,
        #[cfg(feature = "test-support")]
        a_test_support_bearer_session_honours_keep,
        #[cfg(feature = "test-support")]
        a_refresh_during_the_cleanup_survives_clock_skew,
        extras_go_with_their_session,
        the_count_is_what_live_accepts,
        the_session_cookies_are_forges_on_both_transports,
        a_cookie_request_needs_its_source_and_token,
        a_refresh_reads_only_the_cookie,
        the_browser_answers_carry_the_account_and_restriction,
        the_cookies_need_a_checked_source,
        sign_out_revokes_with_an_expired_access_token,
        sign_out_revokes_the_live_access_cookies_session,
        a_sign_out_needs_the_sessions_own_subject_and_a_database,
    ],
    // The tests that need row locks a second connection can see.
    servers: [
        concurrent_refreshes_get_one_pair,
        the_cleanup_and_a_bump_never_wait_for_each_other,
        a_cleanup_batch_holds_no_other_accounts_sessions,
        a_revocation_holds_no_other_accounts_sessions,
        concurrent_rotations_get_one_token,
        another_accounts_token_is_never_locked,
    ],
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
    a_bearer_session_is_live_until_it_ends, a_bearer_session_is_read_by_its_id,
    a_restricted_account_gets_no_bearer_session, a_rotation_replaces_the_token_once,
    bearer_and_browser_sessions_end_apart, the_cap_does_not_age_a_session_rotated_by_a_slow_clock,
    the_cap_revokes_the_oldest_bearer_sessions,
};
#[cfg(feature = "test-support")]
use bearer::{a_test_support_bearer_session_honours_keep, a_test_support_bearer_session_is_live};
#[cfg(feature = "database-container-tests")]
use bearer::{another_accounts_token_is_never_locked, concurrent_rotations_get_one_token};
use browser::{
    a_cookie_request_needs_its_source_and_token, a_refresh_reads_only_the_cookie,
    a_sign_out_needs_the_sessions_own_subject_and_a_database,
    sign_out_revokes_the_live_access_cookies_session,
    sign_out_revokes_with_an_expired_access_token,
    the_browser_answers_carry_the_account_and_restriction, the_cookies_need_a_checked_source,
    the_session_cookies_are_forges_on_both_transports,
};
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
