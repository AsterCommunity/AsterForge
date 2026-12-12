//! The statuses that keep a target's task active.

use super::TaskStatus;

#[test]
fn active_statuses_are_the_unfinished_ones() {
    let active = TaskStatus::ALL
        .into_iter()
        .filter(|status| status.is_active())
        .collect::<Vec<_>>();
    assert_eq!(
        active,
        [
            TaskStatus::Pending,
            TaskStatus::Processing,
            TaskStatus::Canceling,
            TaskStatus::Retry,
        ]
    );
}
