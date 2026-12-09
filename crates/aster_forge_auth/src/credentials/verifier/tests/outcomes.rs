//! Accepted and rejected attempts, input limits and hashing for unknown identifiers.

use super::*;

#[tokio::test]
async fn the_right_password_hands_back_the_account_whatever_its_state() {
    let fixture = fixture(3, 2).await;
    for (identifier, id) in [("alice", 1), (" ALICE ", 1), ("dora", 2)] {
        match fixture.verify(identifier, "right horse").await {
            CredentialOutcome::Accepted(verified) => {
                assert_eq!(verified.account().id, id);
                assert_eq!(
                    verified.identifier().canonical(),
                    identifier.trim().to_lowercase()
                );
                assert!(!verified.needs_rehash());
                // State is the product's to check, only now.
                assert_eq!(verified.into_account().disabled, id == 2);
            }
            other => panic!("{identifier}: {other:?}"),
        }
    }
}

/// Unknown identifiers, accounts without a local password, wrong passwords
/// (including on a disabled account), malformed identifiers and invalid
/// input are all the same opaque rejection; only the audit reason differs.
#[tokio::test]
async fn every_rejection_is_the_same_opaque_outcome() {
    let fixture = fixture(16, 2).await;
    let long_identifier = "a".repeat(DEFAULT_MAX_IDENTIFIER_BYTES.get::<usize>() + 1);
    let long_password = "p".repeat(DEFAULT_MAX_PASSWORD_BYTES.get::<usize>() + 1);
    for (identifier, password, reason) in [
        (
            "nobody",
            "right horse",
            CredentialRejectionReason::UnknownAccount,
        ),
        (
            "extern",
            "right horse",
            CredentialRejectionReason::NoLocalPassword,
        ),
        ("alice", "wrong", CredentialRejectionReason::WrongPassword),
        ("dora", "wrong", CredentialRejectionReason::WrongPassword),
        (
            "bad!name",
            "right horse",
            CredentialRejectionReason::MalformedIdentifier,
        ),
        (
            "   ",
            "right horse",
            CredentialRejectionReason::MalformedIdentifier,
        ),
        ("", "right horse", CredentialRejectionReason::InvalidInput),
        ("alice", "", CredentialRejectionReason::InvalidInput),
        (
            long_identifier.as_str(),
            "right horse",
            CredentialRejectionReason::InvalidInput,
        ),
        (
            "alice",
            long_password.as_str(),
            CredentialRejectionReason::InvalidInput,
        ),
    ] {
        let outcome = fixture.verify(identifier, password).await;
        assert_eq!(rejected(&outcome), Some(reason), "{identifier:?}");
        // The public shape carries nothing but the audit reason.
        assert_eq!(
            format!("{outcome:?}"),
            format!("Rejected(CredentialRejection {{ reason: {reason:?} }})")
        );
    }
    assert_eq!(fixture.lookups(), 4, "lookup only for well-formed input");
    assert_eq!(
        CredentialRejectionReason::WrongPassword.as_str(),
        "wrong_password"
    );
}

#[tokio::test]
async fn input_limits_are_inclusive() {
    let fixture = fixture(16, 2).await;
    let verifier = fixture.verifier.clone().with_limits(CredentialLimits::new(
        crate::credentials::InputBytes::new::<5>(),
        crate::credentials::InputBytes::new::<11>(),
    ));
    let run = |identifier: &'static str, password: &'static str| {
        let verifier = verifier.clone();
        let accounts = fixture.accounts.clone();
        async move {
            verifier
                .verify(
                    CredentialAttempt {
                        identifier,
                        password,
                        source: SOURCE.parse().unwrap(),
                    },
                    |identifier: &LoginIdentifier| {
                        let found = accounts
                            .iter()
                            .find(|(name, _)| *name == identifier.canonical())
                            .map(|(_, account)| account.clone());
                        async move { Ok::<_, Infallible>(found) }
                    },
                )
                .await
                .unwrap()
        }
    };
    assert!(matches!(
        run("alice", "right horse").await,
        CredentialOutcome::Accepted(_)
    ));
    assert_eq!(
        rejected(&run("alice ", "right horse").await),
        Some(CredentialRejectionReason::InvalidInput),
        "6 > 5 identifier bytes"
    );
    assert_eq!(
        rejected(&run("alice", "right horse!").await),
        Some(CredentialRejectionReason::InvalidInput),
        "12 > 11 password bytes"
    );
    assert!(crate::credentials::InputBytes::try_from(0).is_err());
    assert_eq!(
        CredentialLimits::default()
            .max_password_bytes()
            .get::<u32>(),
        1024
    );
}

/// Saturate the hash budget: every account-dependent path stays queued
/// behind it and then takes exactly one permit; invalid input and
/// unparsable identifiers (public rules, no account can match) answer at
/// once without one.
#[tokio::test]
async fn known_and_unknown_identifiers_both_queue_for_exactly_one_hash() {
    let fixture = fixture(16, 1).await;
    let budget = fixture.verifier.hasher.budget_for_tests();
    for (identifier, password, hashes) in [
        ("nobody", "right horse", true),
        ("extern", "right horse", true),
        ("alice", "wrong", true),
        ("alice", "right horse", true),
        ("dora", "wrong", true),
        ("bad!name", "right horse", false),
        ("alice", "", false),
        ("", "right horse", false),
    ] {
        let taken = fixture.verifier.hasher.permits_taken_for_tests();
        let permit = Arc::clone(&budget).acquire_owned().await.unwrap();
        let attempt = fixture.verify(identifier, password);
        tokio::pin!(attempt);
        let finished = tokio::time::timeout(Duration::from_millis(50), &mut attempt).await;
        assert_eq!(finished.is_err(), hashes, "{identifier:?} {password:?}");
        drop(permit);
        if hashes {
            let _ = attempt.await;
        }
        assert_eq!(
            fixture.verifier.hasher.permits_taken_for_tests() - taken,
            usize::from(hashes),
            "{identifier:?} {password:?}"
        );
    }
}
