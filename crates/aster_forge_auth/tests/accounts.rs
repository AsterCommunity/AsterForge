//! The account table through the public API, on every backend (`SQLite` always; `PostgreSQL` and
//! `MySQL` with `database-container-tests`). The table is created only by the accounts domain's
//! migrations, through `run_product_migrations`.
//!
//! - **Startup contract**: the accounts set makes the store ready; without it the store refuses
//!   to connect, naming the table, and creates nothing.
//! - **Creation**: the insert decides, after a read that skips it for a taken key; a taken name
//!   (also a deleted account's) or a live address is an outcome that leaves the transaction
//!   usable; one winner under concurrency; an open creation holds up no unrelated one (#663).
//!   A registration with a taken address holds its name, which answers as an account would.
//! - **Locks**: every lock decides on the row it read under the lock and reads the clock after it;
//!   a first factor and a session count only while the account may sign in at their version, and
//!   recency is judged at the lock.
//! - **Proofs**: a session proof takes only the token kinds and restrictions it allows.
//! - **Writes and reads**: the session version advances or is refused when exhausted, the rehash
//!   compares the old hash, and no read but `any_ever_in` sees a deleted account.

use aster_forge_db::ExecuteSql as _;
mod database_support;
mod kernel_support;

use std::sync::Arc;

use aster_forge_auth::accounts::ACCOUNTS_DOMAIN;
use aster_forge_auth::accounts::lifecycle::Reason;
use aster_forge_auth::accounts::test_support::create_account;
use aster_forge_auth::accounts::{
    Account, AccountLock, AccountStore, AccountStoreError, CorruptValue, Created, NewAccount,
};
use aster_forge_auth::credentials::LoginStore;
use aster_forge_auth::sessions::SessionLock;
use aster_forge_auth::sessions::{LiveRequest, Recency, Revocation, SessionProof};
use aster_forge_auth::sign_in::SignInLock;
use aster_forge_auth::sign_in::{
    FirstFactor, NoSecondFactors, PasskeyVerification, SecondFactorInput,
};
use aster_forge_auth::tokens::Restriction;
use aster_forge_auth::{AccountId, AuthConnection, SessionId};
use aster_forge_db::schema::{ForgeStore as _, SchemaGap, TableSpec};
#[cfg(feature = "database-container-tests")]
use aster_forge_db::testing::clock::LockAwareClock;
#[cfg(feature = "database-container-tests")]
use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
use aster_forge_db::transaction::with_transaction;
use aster_forge_db_migration::{ForgeMigrations, run_product_migrations};
use aster_forge_utils::time::ManualClock;
use chrono::{DateTime, Utc};
use database_support::{Backend, NoProduct, independent_connections, lock};
use kernel_support::*;
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use sea_orm_migration::prelude::*;

// --- Backends -------------------------------------------------------------------------------------

async fn contract(backend: Backend) {
    the_accounts_set_makes_the_store_ready(backend).await;
    without_the_accounts_domain_the_store_names_its_table(backend).await;
    compared_columns_are_byte_exact(backend).await;
    a_corrupt_row_is_refused_not_guessed(backend).await;
    a_new_account_is_returned_locked(backend).await;
    taken_names_and_addresses_are_outcomes(backend).await;
    a_refused_create_leaves_the_transaction_usable(backend).await;
    concurrent_creates_of_one_name_have_one_winner(backend).await;
    concurrent_creates_of_one_address_have_one_winner(backend).await;
    a_lagging_id_sequence_is_retried(backend).await;
    a_lock_finds_live_accounts_only(backend).await;
    a_first_factor_counts_only_at_its_version(backend).await;
    without_second_factors_a_first_factor_signs_in(backend).await;
    a_session_is_judged_under_the_lock(backend).await;
    session_proofs_take_only_what_they_allow(backend).await;
    a_refreshed_session_is_as_recent_as_its_sign_in(backend).await;
    restricted_sessions_lock_through_their_own_proof(backend).await;
    a_reverified_session_counts_as_just_signed_in(backend).await;
    reverify_refuses_what_sign_in_would(backend).await;
    only_the_confirmed_session_moves(backend).await;
    a_password_passes_through_the_verifier(backend).await;
    bumping_the_session_version_ends_sessions(backend).await;
    an_exhausted_session_version_is_refused(backend).await;
    the_hash_replacement_compares_the_old_hash(backend).await;
    the_admission_is_the_sign_in_rule(backend).await;
    an_admitted_login_upgrades_its_row(backend).await;
    a_non_ascii_password_upgrades_its_row(backend).await;
    a_deleted_account_is_invisible_to_every_read(backend).await;
    an_administrator_is_judged_and_the_target_held(backend).await;
    a_purge_locks_deleted_accounts_only(backend).await;
    an_administrator_ends_another_accounts_sessions(backend).await;
    an_administrator_may_need_a_recent_sign_in(backend).await;
    many_accounts_are_read_by_id(backend).await;
    filters_count_live_accounts(backend).await;
    pages_walk_every_order(backend).await;
    a_product_scope_and_restriction_meet_the_filter(backend).await;
    deleted_accounts_page_and_label(backend).await;
    an_unreadable_row_is_set_aside(backend).await;
    search_terms_match_what_they_spell(backend).await;
    more_ids_than_one_statement_takes(backend).await;
    pages_follow_the_databases_order(backend).await;
    a_cursor_survives_its_accounts_deletion(backend).await;
    paging_passes_pages_of_unreadable_rows(backend).await;
    pages_stop_at_their_ceiling(backend).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_accounts() {
    contract(Backend::Sqlite).await;
}

/// Everything a `PostgreSQL` or `MySQL` server runs: the contract, then the tests that need row
/// locks a second connection can see.
#[cfg(feature = "database-container-tests")]
async fn on_a_server(backend: Backend) {
    contract(backend).await;
    recency_reads_the_clock_after_the_lock_wait(backend).await;
    reverify_reads_the_clock_after_the_lock_wait(backend).await;
    a_lock_decides_on_what_committed_while_it_waited(backend).await;
    the_hash_replacement_waits_for_a_password_change(backend).await;
    administrators_lock_in_ascending_id_order(backend).await;
    a_deletion_that_commits_while_the_purge_waits_is_held(backend).await;
    an_administrator_whose_sessions_end_while_waiting_signs_in_again(backend).await;
    the_administrator_reads_the_clock_after_both_locks(backend).await;
    Box::pin(concurrent_first_accounts_record_once(backend)).await;
    Box::pin(open_creations_hold_up_no_unrelated_one(backend)).await;
}

/// The sign-in rule (K5b-1), on every backend, in test functions of its own: nested in the
/// contract, its future would outgrow a debug test thread's stack. The username holds are the
/// account flows' (`tests/flows/holds.rs`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_sign_in_rule() {
    Box::pin(an_account_that_may_not_sign_in_is_absent_at_sign_in(
        Backend::Sqlite,
    ))
    .await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_sign_in_rule() {
    Box::pin(an_account_that_may_not_sign_in_is_absent_at_sign_in(
        Backend::Postgres,
    ))
    .await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_sign_in_rule() {
    Box::pin(an_account_that_may_not_sign_in_is_absent_at_sign_in(
        Backend::MySql,
    ))
    .await;
}

// Boxed: in a debug build these futures are larger than a test thread's 2 MiB stack holds once
// the test pins them on it.
#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_accounts() {
    Box::pin(on_a_server(Backend::Postgres)).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_accounts() {
    Box::pin(on_a_server(Backend::MySql)).await;
}

#[path = "accounts/admin.rs"]
mod admin;
#[path = "accounts/create.rs"]
mod create;
#[path = "accounts/lists.rs"]
mod lists;
#[path = "accounts/lists_edges.rs"]
mod lists_edges;
#[path = "accounts/locks.rs"]
mod locks;
#[path = "accounts/product_role.rs"]
mod product_role;
#[path = "accounts/proofs.rs"]
mod proofs;
#[path = "accounts/reverify.rs"]
mod reverify;
#[path = "accounts/schema.rs"]
mod schema;
#[path = "accounts/writes.rs"]
mod writes;

#[cfg(feature = "database-container-tests")]
use admin::{
    a_deletion_that_commits_while_the_purge_waits_is_held,
    administrators_lock_in_ascending_id_order,
    an_administrator_whose_sessions_end_while_waiting_signs_in_again,
    the_administrator_reads_the_clock_after_both_locks,
};
use admin::{
    a_purge_locks_deleted_accounts_only, an_administrator_ends_another_accounts_sessions,
    an_administrator_is_judged_and_the_target_held, an_administrator_may_need_a_recent_sign_in,
};
use create::{
    a_lagging_id_sequence_is_retried, a_new_account_is_returned_locked,
    a_refused_create_leaves_the_transaction_usable,
    concurrent_creates_of_one_address_have_one_winner,
    concurrent_creates_of_one_name_have_one_winner, taken_names_and_addresses_are_outcomes,
};
#[cfg(feature = "database-container-tests")]
use create::{concurrent_first_accounts_record_once, open_creations_hold_up_no_unrelated_one};
use lists::{
    a_product_scope_and_restriction_meet_the_filter, deleted_accounts_page_and_label,
    filters_count_live_accounts, many_accounts_are_read_by_id, pages_walk_every_order,
};
use lists_edges::{
    a_cursor_survives_its_accounts_deletion, an_unreadable_row_is_set_aside,
    more_ids_than_one_statement_takes, pages_follow_the_databases_order,
    pages_stop_at_their_ceiling, paging_passes_pages_of_unreadable_rows,
    search_terms_match_what_they_spell,
};
use locks::{
    a_first_factor_counts_only_at_its_version, a_lock_finds_live_accounts_only,
    a_session_is_judged_under_the_lock, without_second_factors_a_first_factor_signs_in,
};
#[cfg(feature = "database-container-tests")]
use locks::{
    a_lock_decides_on_what_committed_while_it_waited, hold_the_account,
    recency_reads_the_clock_after_the_lock_wait,
};
use proofs::{
    a_password_passes_through_the_verifier, a_refreshed_session_is_as_recent_as_its_sign_in,
    an_account_that_may_not_sign_in_is_absent_at_sign_in,
    restricted_sessions_lock_through_their_own_proof, session_proofs_take_only_what_they_allow,
};
#[cfg(feature = "database-container-tests")]
use reverify::reverify_reads_the_clock_after_the_lock_wait;
use reverify::{
    a_reverified_session_counts_as_just_signed_in, only_the_confirmed_session_moves,
    reverify_refuses_what_sign_in_would,
};
use schema::{
    a_corrupt_row_is_refused_not_guessed, compared_columns_are_byte_exact,
    the_accounts_set_makes_the_store_ready, without_the_accounts_domain_the_store_names_its_table,
};
#[cfg(feature = "database-container-tests")]
use writes::the_hash_replacement_waits_for_a_password_change;
use writes::{
    a_deleted_account_is_invisible_to_every_read, a_non_ascii_password_upgrades_its_row,
    an_admitted_login_upgrades_its_row, an_exhausted_session_version_is_refused,
    bumping_the_session_version_ends_sessions, the_admission_is_the_sign_in_rule,
    the_hash_replacement_compares_the_old_hash,
};
