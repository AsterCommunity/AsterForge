//! The contract every backend runs, in groups. A debug build keeps a stack slot for each future
//! a poll function builds (`Box::pin(case(backend))` builds it in the caller's frame first), so
//! one `async fn` awaiting every case had a frame of the sum of all of them: over 1.1 MiB of the
//! 2 MiB test stack, and a deep case beneath it overflowed on `MySQL` now and then. Each group is
//! a plain `fn` that boxes its future where it is built (as `creation::cases`), so a group's frame
//! is the sum of its own cases' and [`cases`] holds only boxes.

use std::pin::Pin;

use super::*;

/// Every group, in order.
pub(super) fn cases(backend: Backend) -> Pin<Box<impl Future<Output = ()>>> {
    Box::pin(async move {
        mail(backend).await;
        registrations(backend).await;
        activation_and_reset(backend).await;
        administration(backend).await;
        deletion_and_password(backend).await;
        purges(backend).await;
        windows(backend).await;
    })
}

/// The request rows and what a failing delivery loses.
fn mail(backend: Backend) -> Pin<Box<impl Future<Output = ()>>> {
    Box::pin(async move {
        rows::password_reset_rows(backend).await;
        rows::activation_rows(backend).await;
        rows::the_allowance_of_new_links_and_repeats(backend).await;
        losses::a_failing_request_is_dropped_and_takes_nothing(backend).await;
        losses::a_panicking_request_is_dropped_and_the_worker_goes_on(backend).await;
        losses::a_request_retried_once_mails_and_audits_once(backend).await;
        losses::a_dropped_worker_rolls_its_delivery_back(backend).await;
        losses::a_failing_audit_rolls_the_mail_back(backend).await;
        losses::a_mailed_link_writes_its_outbox_and_audit_rows(backend).await;
        losses::a_declined_audit_still_mails(backend).await;
        losses::forge_owns_the_key_and_the_recipient(backend).await;
        losses::a_second_reset_supersedes_the_unsent_first(backend).await;
        losses::a_delivered_mail_wakes_the_outbox_consumer(backend).await;
    })
}

/// Registration, and a hold answered as an account.
fn registrations(backend: Backend) -> Pin<Box<impl Future<Output = ()>>> {
    Box::pin(async move {
        Box::pin(registration::registration_mails_the_link_after_the_commit(
            backend,
        ))
        .await;
        Box::pin(registration::a_stopped_worker_still_registers_and_a_resend_mails(backend)).await;
        Box::pin(registration::an_assumed_registration_mails_and_holds_nothing(backend)).await;
        Box::pin(registration::an_assumed_registration_signs_in_with_its_first_factor(backend))
            .await;
        Box::pin(registration::password_sign_in_off_refuses_every_registration(backend)).await;
        Box::pin(registration::the_registration_window_follows_the_policy(
            backend,
        ))
        .await;
        Box::pin(registration::a_taken_address_answers_as_a_free_one(backend)).await;
        Box::pin(registration::taken_address_notices_have_their_own_allowance(backend)).await;
        Box::pin(holds::a_hold_answers_as_an_account_would(backend)).await;
    })
}

/// Activation and the password reset.
fn activation_and_reset(backend: Backend) -> Pin<Box<impl Future<Output = ()>>> {
    Box::pin(async move {
        activation::the_activation_needs_the_password(backend).await;
        activation::the_activation_clears_the_allowance(backend).await;
        activation::a_live_link_is_refused_for_a_changed_account(backend).await;
        activation::password_sign_in_off_activates_without_a_sign_in(backend).await;
        activation::a_dead_link_checks_no_password(backend).await;
        activation::an_unparseable_username_cannot_activate(backend).await;
        reset::a_reset_sets_the_password(backend).await;
        Box::pin(reset::each_password_change_keeps_its_notice(backend)).await;
        reset::an_unproven_reset_removes_credentials(backend).await;
        reset::a_refused_reset_writes_only_its_audit(backend).await;
        reset::links_issued_before_a_reset_die_with_it(backend).await;
        reset::password_sign_in_off_refuses_the_reset(backend).await;
        reset::a_reset_proves_an_account_awaiting_activation(backend).await;
    })
}

/// The administrator's changes, one and in a batch.
fn administration(backend: Backend) -> Pin<Box<impl Future<Output = ()>>> {
    Box::pin(async move {
        Box::pin(admin::a_required_password_change_signs_out_everywhere(
            backend,
        ))
        .await;
        Box::pin(admin::a_temporary_password_ends_the_reset_links(backend)).await;
        Box::pin(admin::a_temporary_password_keeps_the_standing(backend)).await;
        Box::pin(admin::disabling_ends_the_reset_links(backend)).await;
        Box::pin(admin::activation_by_an_administrator_ends_the_window(
            backend,
        ))
        .await;
        Box::pin(admin::removing_second_factors_ends_sessions(backend)).await;
        Box::pin(admin::a_rename_claims_the_name(backend)).await;
        Box::pin(admin::the_product_decides_and_the_actor_is_audited(backend)).await;
        Box::pin(admin::new_passwords_meet_the_policy_and_are_hashed_as_typed(backend)).await;
        Box::pin(admin::stored_passwords_outside_the_policy_still_sign_in(
            backend,
        ))
        .await;
        Box::pin(admin::the_validator_and_the_hash_agree(backend)).await;
        Box::pin(admin_batch::a_batch_is_applied_in_order(backend)).await;
        Box::pin(admin_batch::a_refused_batch_writes_nothing(backend)).await;
        Box::pin(admin_batch::the_checks_read_the_batch_so_far(backend)).await;
    })
}

/// The account purge a deletion queues, and its reconcile.
fn purges(backend: Backend) -> Pin<Box<impl Future<Output = ()>>> {
    Box::pin(async move {
        Box::pin(purge::the_purge_runs_the_products_batches_until_done(
            backend,
        ))
        .await;
        Box::pin(purge::a_purge_of_a_live_or_unknown_account_runs_no_batch(
            backend,
        ))
        .await;
        Box::pin(purge::a_failing_batch_rolls_back_and_is_retried(backend)).await;
        Box::pin(purge::a_fatal_batch_ends_the_purge_failed(backend)).await;
        Box::pin(purge::five_retryable_failures_end_the_purge_failed(backend)).await;
        Box::pin(purge_reconcile::a_failed_purge_is_retried_until_it_finishes(backend)).await;
        Box::pin(purge_reconcile::a_canceled_purge_is_queued_again(backend)).await;
        Box::pin(purge_reconcile::a_live_purge_is_not_duplicated(backend)).await;
        Box::pin(purge_reconcile::the_reconcile_is_bounded(backend)).await;
    })
}

/// Deletion and the password change.
fn deletion_and_password(backend: Backend) -> Pin<Box<impl Future<Output = ()>>> {
    Box::pin(async move {
        Box::pin(deletion::a_deletion_leaves_nothing_that_reaches_the_account(backend)).await;
        Box::pin(deletion::the_purge_task_commits_with_the_deletion(backend)).await;
        Box::pin(deletion::a_kept_name_is_released_on_demand(backend)).await;
        Box::pin(deletion::nothing_deletes_or_hands_over_an_account_by_itself(backend)).await;
        Box::pin(deletion::ids_are_never_reused(backend)).await;
        Box::pin(password::a_change_keeps_this_session_and_ends_the_rest(
            backend,
        ))
        .await;
        Box::pin(password::a_restricted_session_goes_on_unrestricted(backend)).await;
        Box::pin(password::a_refused_change_writes_nothing(backend)).await;
        Box::pin(password::a_change_after_sessions_ended_is_refused(backend)).await;
        Box::pin(password_others::a_change_ends_every_other_way_in(backend)).await;
        Box::pin(password_others::a_stale_session_spends_no_backoff(backend)).await;
        // Credentials removed by a reset, with feature `external` (in this group: room on the
        // stack, see the module doc).
        #[cfg(feature = "external")]
        Box::pin(reset::an_unproven_reset_removes_the_external_identities(
            backend,
        ))
        .await;
    })
}

/// The window of a reset and of an unactivated account.
fn windows(backend: Backend) -> Pin<Box<impl Future<Output = ()>>> {
    Box::pin(async move {
        reset::a_reset_past_the_window_is_refused(backend).await;
        Box::pin(unactivated::an_unactivated_account_is_removed_after_its_window(backend)).await;
        Box::pin(upkeep::the_account_upkeep_removes_an_expired_registration(
            backend,
        ))
        .await;
        Box::pin(activation_lifetime::activation_links_end_with_the_window(
            backend,
        ))
        .await;
        Box::pin(activation_lifetime::a_window_change_applies_to_later_links(
            backend,
        ))
        .await;
        Box::pin(unactivated::an_account_activated_meanwhile_stays(backend)).await;
        Box::pin(unactivated::a_referenced_account_is_skipped(backend)).await;
        Box::pin(unactivated::kept_and_failing_accounts_do_not_stall_the_removal(backend)).await;
        Box::pin(unactivated::an_imported_account_is_never_removed(backend)).await;
        Box::pin(unactivated::a_store_error_ends_the_run(backend)).await;
        Box::pin(unactivated::the_last_removal_keeps_setup_closed(backend)).await;
        Box::pin(unactivated::a_name_is_freed_alike_behind_a_backlog(backend)).await;
        Box::pin(unactivated::a_hold_taken_while_placeholders_go_survives(
            backend,
        ))
        .await;
    })
}
