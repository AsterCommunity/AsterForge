//! The email change cases (K6, design §3.4) on every backend: `flows/email_change.rs` and
//! `flows/email_change_more.rs`, registered as their own group.

use super::Backend;
use super::email_change::{
    a_change_is_confirmed_in_the_accounts_session, a_new_address_needs_a_recent_sign_in,
    a_taken_address_answers_alike, an_address_taken_meanwhile_spends_the_link,
    only_the_accounts_session_confirms,
};
#[cfg(feature = "database-container-tests")]
use super::email_change::{
    a_held_owner_row_does_not_delay_a_request,
    an_address_taken_during_the_confirmation_spends_the_link,
};
use super::email_change_more::{
    a_moved_confirmed_address_leaves_a_resend_nothing_to_mail,
    a_moved_confirmed_address_refuses_its_change_link, a_reset_ends_a_pending_change,
    an_administrator_changes_the_address, an_expired_bound_link_is_mailed_again,
    confirming_the_own_address_proves_it_without_a_change_notice,
    the_own_address_typed_in_another_case_is_proven, the_policy_and_the_allowance_decide,
};

crate::database_support::backend_tests! {
    every: [
        a_change_is_confirmed_in_the_accounts_session,
        a_taken_address_answers_alike,
        a_new_address_needs_a_recent_sign_in,
        only_the_accounts_session_confirms,
        an_address_taken_meanwhile_spends_the_link,
        the_policy_and_the_allowance_decide,
        a_reset_ends_a_pending_change,
        an_administrator_changes_the_address,
        a_moved_confirmed_address_refuses_its_change_link,
        a_moved_confirmed_address_leaves_a_resend_nothing_to_mail,
        an_expired_bound_link_is_mailed_again,
        confirming_the_own_address_proves_it_without_a_change_notice,
        the_own_address_typed_in_another_case_is_proven,
    ],
    servers: [
        an_address_taken_during_the_confirmation_spends_the_link,
        a_held_owner_row_does_not_delay_a_request,
    ],
}
