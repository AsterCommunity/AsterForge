//! The retry policy's attempt budget is validated once, at construction, like the send
//! timeout: a policy of zero attempts would land every delivery in a terminal failure on its
//! first transient error, silently.

use super::{DEFAULT_ERROR_MAX_LEN, MailOutboxRetryPolicy};
use crate::MailOutboxRetryPolicyError;

/// Zero and negative attempt budgets are refused at construction; one attempt is accepted.
#[test]
fn the_retry_policy_requires_at_least_one_attempt() {
    for refused in [0, -1, i32::MIN] {
        assert_eq!(
            MailOutboxRetryPolicy::new(refused, DEFAULT_ERROR_MAX_LEN),
            Err(MailOutboxRetryPolicyError::NoAttempts),
            "{refused}"
        );
    }
    let accepted = MailOutboxRetryPolicy::new(1, DEFAULT_ERROR_MAX_LEN)
        .expect("one attempt is a valid policy");
    assert_eq!(accepted.max_attempts(), 1);
    // attempt_count is the post-delivery count: with a budget of one, the first failed
    // delivery is already terminal, and a later count stays terminal.
    assert!(
        accepted.should_permanently_fail(1),
        "the single attempt's failure is terminal"
    );
    assert!(
        accepted.should_permanently_fail(2),
        "past the budget the row fails"
    );
    assert_eq!(
        MailOutboxRetryPolicyError::NoAttempts.to_string(),
        "the mail outbox retry policy must allow at least one delivery attempt"
    );
}

/// A zero error cap would store an empty `last_error` for every failed row; one character is the
/// smallest useful policy and is accepted, with longer messages truncated at it.
#[test]
fn the_retry_policy_requires_a_non_empty_error_cap() {
    assert_eq!(
        MailOutboxRetryPolicy::new(3, 0),
        Err(MailOutboxRetryPolicyError::NoErrorLength)
    );
    assert_eq!(
        MailOutboxRetryPolicyError::NoErrorLength.to_string(),
        "the mail outbox retry policy must keep at least one character of a delivery error"
    );
    let one = MailOutboxRetryPolicy::new(3, 1).expect("one character is a valid cap");
    assert_eq!(one.max_error_len(), 1);
    assert_eq!(one.truncate_error("failure"), "f");
    let minimum = MailOutboxRetryPolicy::new(3, 1).expect("smallest cap");
    assert_eq!(minimum.truncate_error(""), "");
}
