//! Mailpit container contract: both ports pass the readiness probe and a healthy container is
//! reused.
#![cfg(feature = "smtp")]

use aster_forge_test::{smtp::SmtpTestContainer, suite::TestContainerSuite};

#[tokio::test]
async fn mailpit_is_ready_and_reused() {
    use futures::FutureExt;
    let suite = TestContainerSuite::new(&format!("forge-test-smtp-{}", std::process::id()));
    // Run the scenario to completion or panic, then remove the suite before reporting either.
    let scenario = std::panic::AssertUnwindSafe(async {
        let first = SmtpTestContainer::start(&suite).await;
        let second = SmtpTestContainer::start(&suite).await;
        second.clear_messages().await;
        (
            first.smtp_address(),
            second.smtp_address(),
            second.message_count().await,
        )
    })
    .catch_unwind()
    .await;
    let removed = suite.remove_containers().await;
    let _ = std::fs::remove_dir_all(suite.state_dir());
    let (first, second, messages) =
        scenario.unwrap_or_else(|panic| std::panic::resume_unwind(panic));

    assert_eq!(first, second, "a healthy Mailpit container is reused");
    assert_eq!(messages, 0);
    assert_eq!(removed, 1);
}
