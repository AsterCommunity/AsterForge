//! Mailpit test container contracts: SMTP-level readiness and one mailbox per suite.
#![cfg(feature = "smtp")]

use aster_forge_test::{smtp::SmtpTestContainer, suite::TestContainerSuite};

#[tokio::test]
async fn each_suite_gets_its_own_ready_mailbox() {
    let first = SmtpTestContainer::start(&TestContainerSuite::new("forge-test-mail-a")).await;
    let second = SmtpTestContainer::start(&TestContainerSuite::new("forge-test-mail-b")).await;
    assert_ne!(
        first.smtp_address(),
        second.smtp_address(),
        "suites must not share a mailbox"
    );

    // Reuse within a suite attaches to the same mailbox.
    let reused = SmtpTestContainer::start(&TestContainerSuite::new("forge-test-mail-a")).await;
    assert_eq!(reused.smtp_address(), first.smtp_address());
    first.clear_messages().await;
    assert_eq!(reused.message_count().await, 0);
}
