use std::time::Duration;

use super::{
    BACKGROUND_TASK_DISPATCH_ERROR_BACKOFF_CAP, BackgroundTaskDispatchBackoff,
    BackgroundTaskDispatchIteration, BackgroundTaskDispatchTrigger,
};

#[test]
fn background_task_dispatch_zero_base_interval_uses_minimum_delay() {
    let base = Duration::ZERO;
    let max = Duration::from_secs(30);
    let mut backoff = BackgroundTaskDispatchBackoff::new(base, max);

    assert_eq!(backoff.sleep_duration(base, max), Duration::from_secs(1));

    backoff.record_iteration(
        BackgroundTaskDispatchTrigger::Timer,
        BackgroundTaskDispatchIteration::idle(),
        base,
        max,
    );
    assert_eq!(backoff.sleep_duration(base, max), Duration::from_secs(2));
}

#[test]
fn background_task_dispatch_backoff_grows_on_idle_and_caps() {
    let base = Duration::from_secs(5);
    let max = Duration::from_secs(30);
    let mut backoff = BackgroundTaskDispatchBackoff::new(base, max);

    assert_eq!(backoff.sleep_duration(base, max), base);

    backoff.record_iteration(
        BackgroundTaskDispatchTrigger::Timer,
        BackgroundTaskDispatchIteration::idle(),
        base,
        max,
    );
    assert_eq!(backoff.sleep_duration(base, max), Duration::from_secs(10));

    backoff.record_iteration(
        BackgroundTaskDispatchTrigger::Timer,
        BackgroundTaskDispatchIteration::idle(),
        base,
        max,
    );
    assert_eq!(backoff.sleep_duration(base, max), Duration::from_secs(20));

    backoff.record_iteration(
        BackgroundTaskDispatchTrigger::Timer,
        BackgroundTaskDispatchIteration::idle(),
        base,
        max,
    );
    assert_eq!(backoff.sleep_duration(base, max), max);

    backoff.record_iteration(
        BackgroundTaskDispatchTrigger::Timer,
        BackgroundTaskDispatchIteration::idle(),
        base,
        max,
    );
    assert_eq!(backoff.sleep_duration(base, max), max);
}

#[test]
fn background_task_dispatch_backoff_resets_on_wakeup_and_activity() {
    let base = Duration::from_secs(5);
    let max = Duration::from_mins(1);
    let mut backoff = BackgroundTaskDispatchBackoff::new(base, max);

    backoff.record_iteration(
        BackgroundTaskDispatchTrigger::Timer,
        BackgroundTaskDispatchIteration::idle(),
        base,
        max,
    );
    backoff.record_iteration(
        BackgroundTaskDispatchTrigger::Timer,
        BackgroundTaskDispatchIteration::idle(),
        base,
        max,
    );
    assert_eq!(backoff.sleep_duration(base, max), Duration::from_secs(20));

    backoff.record_iteration(
        BackgroundTaskDispatchTrigger::Wakeup,
        BackgroundTaskDispatchIteration::idle(),
        base,
        max,
    );
    assert_eq!(backoff.sleep_duration(base, max), base);

    backoff.record_iteration(
        BackgroundTaskDispatchTrigger::Timer,
        BackgroundTaskDispatchIteration::idle(),
        base,
        max,
    );
    assert_eq!(backoff.sleep_duration(base, max), Duration::from_secs(10));

    backoff.record_iteration(
        BackgroundTaskDispatchTrigger::Timer,
        BackgroundTaskDispatchIteration::active(),
        base,
        max,
    );
    assert_eq!(backoff.sleep_duration(base, max), base);
}

#[test]
fn background_task_dispatch_backoff_never_polls_faster_than_normal_after_error() {
    let base = Duration::from_secs(30);
    let max = Duration::from_mins(2);
    let mut backoff = BackgroundTaskDispatchBackoff::new(base, max);

    backoff.record_iteration(
        BackgroundTaskDispatchTrigger::Timer,
        BackgroundTaskDispatchIteration::failed(),
        base,
        max,
    );
    assert_eq!(backoff.sleep_duration(base, max), base);

    let short_base = Duration::from_secs(1);
    let mut short_backoff = BackgroundTaskDispatchBackoff::new(short_base, max);
    short_backoff.record_iteration(
        BackgroundTaskDispatchTrigger::Timer,
        BackgroundTaskDispatchIteration::failed(),
        short_base,
        max,
    );
    assert_eq!(
        short_backoff.sleep_duration(short_base, max),
        BACKGROUND_TASK_DISPATCH_ERROR_BACKOFF_CAP
    );

    backoff.record_iteration(
        BackgroundTaskDispatchTrigger::Timer,
        BackgroundTaskDispatchIteration::idle(),
        base,
        max,
    );
    assert_eq!(backoff.sleep_duration(base, max), Duration::from_mins(1));
}
