//! Mailpit container contract: both ports pass the readiness probe and a healthy container is
//! reused.
#![cfg(feature = "smtp")]

use aster_forge_test::{smtp::SmtpTestContainer, suite::TestContainerSuite};

#[tokio::test]
async fn mailpit_is_ready_and_reused() {
    let suite = TestContainerSuite::new(&format!("forge-test-smtp-{}", std::process::id()));
    let first = SmtpTestContainer::start(&suite).await;
    let second = SmtpTestContainer::start(&suite).await;

    assert_eq!(first.smtp_address(), second.smtp_address());
    second.clear_messages().await;
    assert_eq!(second.message_count().await, 0);
    assert_eq!(suite.remove_containers().await, 1);
    std::fs::remove_dir_all(suite.state_dir()).expect("suite state directory should be removed");
}
