use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::reverse_dns::ReverseDns;

use super::ScriptedConfigNotifier;
use crate::system::{ConfigChangeNotifier, ConfigReloadMessage, ConfigSyncRuntime};
use crate::{ConfigCoreError, ConfigNotificationError};

fn message(key: &str) -> ConfigReloadMessage {
    ConfigReloadMessage::new(
        ReverseDns::new("com.astercosm.test"),
        RuntimeId::generate(),
        [key],
    )
}

#[tokio::test]
async fn records_accepted_messages_and_counts_every_publish_attempt() {
    let notifier = ScriptedConfigNotifier::default();
    let first = message("site.title");
    let second = message("site.logo");
    notifier
        .publish_reload(first.clone())
        .await
        .expect("publish succeeds");
    assert_eq!(notifier.publish_attempts(), 1);
    assert_eq!(notifier.published(), vec![first.clone()]);

    let clone = notifier.clone();
    clone
        .publish_reload(second.clone())
        .await
        .expect("publish succeeds");
    assert_eq!(notifier.publish_attempts(), 2);
    assert_eq!(notifier.published(), vec![first, second]);
}

#[tokio::test]
async fn fail_next_publishes_fails_that_many_attempts_then_records_again() {
    let notifier = ScriptedConfigNotifier::default();
    notifier.fail_next_publishes(2);
    let rejected = message("site.title");
    let accepted = message("site.logo");
    for attempt in 1..=2 {
        let error = notifier
            .publish_reload(rejected.clone())
            .await
            .expect_err("scripted failure");
        assert!(matches!(
            error,
            ConfigCoreError::Notification(ConfigNotificationError::ChannelClosed)
        ));
        assert_eq!(notifier.publish_attempts(), attempt);
    }
    notifier
        .publish_reload(accepted.clone())
        .await
        .expect("failures are spent");
    assert_eq!(notifier.publish_attempts(), 3);
    assert_eq!(notifier.published(), vec![accepted]);
}

#[tokio::test]
async fn fail_all_publishes_rejects_every_attempt_and_subscribe_fails() {
    let notifier = ScriptedConfigNotifier::default();
    notifier.fail_all_publishes();
    for attempt in 1..=2 {
        let error = notifier
            .publish_reload(message("site.title"))
            .await
            .expect_err("every publish fails");
        assert!(matches!(
            error,
            ConfigCoreError::Notification(ConfigNotificationError::ChannelClosed)
        ));
        assert_eq!(notifier.publish_attempts(), attempt);
    }
    assert_eq!(notifier.published(), Vec::<ConfigReloadMessage>::new());
    let error = notifier.subscribe().await.err().expect("subscribe fails");
    assert!(matches!(
        error,
        ConfigCoreError::Notification(ConfigNotificationError::ChannelClosed)
    ));
}

#[test]
fn disabled_for_takes_only_the_namespace() {
    let namespace = ReverseDns::new("com.astercosm.test");
    let runtime = ConfigSyncRuntime::disabled_for(namespace.clone());
    assert!(!runtime.enabled());
    assert_eq!(runtime.namespace(), &namespace);
    assert!(runtime.runtime_id().as_str().starts_with("runtime-"));
}

#[tokio::test]
async fn zero_failures_succeeds_and_zero_clears_scripted_failures() {
    let notifier = ScriptedConfigNotifier::default();
    notifier.fail_next_publishes(0);
    notifier
        .publish_reload(message("site.first"))
        .await
        .expect("zero scripted failures accepts publishes");
    notifier.fail_next_publishes(2);
    notifier.fail_next_publishes(0);
    notifier
        .publish_reload(message("site.second"))
        .await
        .expect("zero clears earlier failures");
    notifier.fail_all_publishes();
    notifier.fail_next_publishes(0);
    notifier
        .publish_reload(message("site.third"))
        .await
        .expect("zero clears fail_all_publishes");
    assert_eq!(notifier.publish_attempts(), 3);
    assert_eq!(notifier.published().len(), 3);
}

#[tokio::test]
async fn concurrent_publishes_consume_scripted_failures_exactly_once() {
    let notifier = ScriptedConfigNotifier::default();
    notifier.fail_next_publishes(2);
    let mut tasks = tokio::task::JoinSet::new();
    for index in 0..5 {
        let notifier = notifier.clone();
        tasks.spawn(async move {
            notifier
                .publish_reload(message(&format!("site.k{index}")))
                .await
        });
    }
    let (mut accepted, mut failed) = (0, 0);
    while let Some(result) = tasks.join_next().await {
        match result.expect("publish task") {
            Ok(()) => accepted += 1,
            Err(error) => {
                assert!(matches!(
                    error,
                    ConfigCoreError::Notification(ConfigNotificationError::ChannelClosed)
                ));
                failed += 1;
            }
        }
    }
    assert_eq!((accepted, failed), (3, 2));
    assert_eq!(notifier.publish_attempts(), 5);

    let mut keys: Vec<String> = notifier
        .published()
        .into_iter()
        .flat_map(|message| message.keys)
        .collect();
    keys.sort();
    assert_eq!(keys.len(), 3, "accepted messages are all recorded");
    keys.dedup();
    assert_eq!(keys.len(), 3, "no accepted message is recorded twice");
    assert!(
        keys.iter()
            .all(|key| (0..5).any(|i| key == &format!("site.k{i}")))
    );
}
