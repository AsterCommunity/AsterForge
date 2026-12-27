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
