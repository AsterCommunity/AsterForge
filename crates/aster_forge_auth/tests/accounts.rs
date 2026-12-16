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
use aster_forge_auth::sessions::{LiveRequest, Recency, Revocation, SessionProof, Sessions};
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

database_support::backend_tests! {
    every: [
        the_accounts_set_makes_the_store_ready,
        without_the_accounts_domain_the_store_names_its_table,
        compared_columns_are_byte_exact,
        a_corrupt_row_is_refused_not_guessed,
        a_new_account_is_returned_locked,
        taken_names_and_addresses_are_outcomes,
        a_refused_create_leaves_the_transaction_usable,
        concurrent_creates_of_one_name_have_one_winner,
        concurrent_creates_of_one_address_have_one_winner,
        a_lagging_id_sequence_is_retried,
        a_lock_finds_live_accounts_only,
        a_first_factor_counts_only_at_its_version,
        without_second_factors_a_first_factor_signs_in,
        a_session_is_judged_under_the_lock,
        the_recency_shown_is_the_locks,
        session_proofs_take_only_what_they_allow,
        a_refreshed_session_is_as_recent_as_its_sign_in,
        restricted_sessions_lock_through_their_own_proof,
        a_reverified_session_counts_as_just_signed_in,
        reverify_refuses_what_sign_in_would,
        only_the_confirmed_session_moves,
        a_password_passes_through_the_verifier,
        bumping_the_session_version_ends_sessions,
        an_exhausted_session_version_is_refused,
        the_hash_replacement_compares_the_old_hash,
        the_admission_is_the_sign_in_rule,
        an_admitted_login_upgrades_its_row,
        a_non_ascii_password_upgrades_its_row,
        a_deleted_account_is_invisible_to_every_read,
        an_administrator_is_judged_and_the_target_held,
        a_purge_locks_deleted_accounts_only,
        an_administrator_ends_another_accounts_sessions,
        an_administrator_may_need_a_recent_sign_in,
        many_accounts_are_read_by_id,
        filters_count_live_accounts,
        pages_walk_every_order,
        a_product_scope_and_restriction_meet_the_filter,
        deleted_accounts_page_and_label,
        an_unreadable_row_is_set_aside,
        search_terms_match_what_they_spell,
        more_ids_than_one_statement_takes,
        pages_follow_the_databases_order,
        a_cursor_survives_its_accounts_deletion,
        paging_passes_pages_of_unreadable_rows,
        pages_stop_at_their_ceiling,
        // The sign-in rule (K5b-1). The username holds are the account flows'
        // (`tests/flows/holds.rs`).
        an_account_that_may_not_sign_in_is_absent_at_sign_in,
    ],
    // The tests that need row locks a second connection can see.
    servers: [
        recency_reads_the_clock_after_the_lock_wait,
        reverify_reads_the_clock_after_the_lock_wait,
        a_lock_decides_on_what_committed_while_it_waited,
        the_hash_replacement_waits_for_a_password_change,
        administrators_lock_in_ascending_id_order,
        a_deletion_that_commits_while_the_purge_waits_is_held,
        an_administrator_whose_sessions_end_while_waiting_signs_in_again,
        the_administrator_reads_the_clock_after_both_locks,
        concurrent_first_accounts_record_once,
        open_creations_hold_up_no_unrelated_one,
    ],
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
    a_session_is_judged_under_the_lock, the_recency_shown_is_the_locks,
    without_second_factors_a_first_factor_signs_in,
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
