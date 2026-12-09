use super::*;

#[tokio::test]
async fn all_subscribers_retain_notifications_without_registered_waiters() {
    let wakeup = TaskWakeup::default();
    let mut first = wakeup.subscribe();
    let mut second = wakeup.subscribe();
    wakeup.notify();
    wakeup.notify();
    first.changed().await.unwrap();
    second.changed().await.unwrap();
    assert!(!first.has_changed().unwrap());
    assert!(!second.has_changed().unwrap());
    assert!(!TaskWakeup::default().subscribe().has_changed().unwrap());
}

#[tokio::test]
async fn canceled_wait_and_separate_instances_do_not_lose_or_share_changes() {
    let first = TaskWakeup::default();
    let second = TaskWakeup::default();
    let mut receiver = first.subscribe();
    let isolated = second.subscribe();
    {
        let waiting = receiver.changed();
        tokio::pin!(waiting);
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(
                waiting.as_mut().poll(cx).is_pending()
            ))
            .await
        );
    }
    first.notify();
    receiver.changed().await.unwrap();
    assert!(!isolated.has_changed().unwrap());
    assert_ne!(first.id(), second.id());
}

#[cfg(feature = "test-support")]
mod observer {
    use super::*;

    #[test]
    fn take_reports_each_burst_of_notifications_once() {
        let wakeup = TaskWakeup::default();
        let mut observer = wakeup.observe();
        assert!(!observer.take());
        wakeup.notify();
        assert!(observer.take());
        assert!(!observer.take());
        for _ in 0..3 {
            wakeup.notify();
        }
        assert!(observer.take());
        assert!(!observer.take());
    }

    #[test]
    fn notifications_before_observe_are_not_seen_like_a_late_runner() {
        let wakeup = TaskWakeup::default();
        wakeup.notify();
        let mut observer = wakeup.observe();
        assert!(!observer.take());
        // A runner subscribed at the same moment agrees.
        assert!(!wakeup.subscribe().has_changed().unwrap());
    }

    #[tokio::test]
    async fn observer_agrees_with_a_runner_subscribed_at_the_same_time() {
        let wakeup = TaskWakeup::default();
        let mut observer = wakeup.observe();
        let mut runner = wakeup.subscribe();
        wakeup.notify();
        wakeup.notify();
        assert!(observer.take());
        runner.changed().await.unwrap();
        assert!(!observer.take());
        assert!(!runner.has_changed().unwrap());
    }

    #[test]
    fn observers_are_independent_and_follow_their_own_wakeup() {
        let wakeup = TaskWakeup::default();
        let other = TaskWakeup::default();
        let mut first = wakeup.observe();
        let mut second = wakeup.observe();
        let mut isolated = other.observe();
        // A clone notifies the same subscribers.
        wakeup.clone().notify();
        assert!(first.take());
        assert!(!isolated.take());
        // The first observer's take does not consume the second's notification.
        assert!(second.take());
        assert!(!second.take());
    }

    #[test]
    fn a_notification_survives_dropping_every_wakeup_handle() {
        let wakeup = TaskWakeup::default();
        let mut observer = wakeup.observe();
        wakeup.notify();
        drop(wakeup);
        assert!(observer.take());
        assert!(!observer.take());
    }
}
