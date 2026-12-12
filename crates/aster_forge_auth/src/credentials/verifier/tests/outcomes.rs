//! Accepted and rejected attempts, input limits and hashing for unknown identifiers.

#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use super::*;

#[tokio::test]
async fn the_right_password_hands_back_the_account_whatever_its_state() {
    let fixture = fixture(3, 2).await;
    for (identifier, id) in [("alice", 1), (" ALICE ", 1), ("dora", 2)] {
        match fixture.verify(identifier, "right horse").await {
            CredentialOutcome::Accepted(verified) => {
                let (admitted, hashes) = admit_counting(&fixture.verifier, verified).await;
                assert_eq!(admitted.account().id, id);
                assert_eq!(
                    admitted.identifier().canonical(),
                    identifier.trim().to_lowercase()
                );
                assert_eq!(hashes, 0, "a current hash");
                // State is the store's to judge, at the admission.
                assert_eq!(admitted.account().disabled, id == 2);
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

/// The byte limits are inclusive: a 1024-byte password is hashed (wrong), 1025 is refused
/// unhashed; a 513-byte identifier is refused before parsing, 512 bytes reach the parser.
#[tokio::test]
async fn input_limits_are_inclusive() {
    let fixture = fixture(16, 2).await;
    let longest = "x".repeat(DEFAULT_MAX_PASSWORD_BYTES.get::<usize>());
    assert_eq!(
        rejected(&fixture.verify("alice", &longest).await),
        Some(CredentialRejectionReason::WrongPassword)
    );
    assert_eq!(
        rejected(&fixture.verify("alice", &format!("{longest}x")).await),
        Some(CredentialRejectionReason::InvalidInput)
    );
    let identifier = "a".repeat(DEFAULT_MAX_IDENTIFIER_BYTES.get::<usize>());
    assert_eq!(
        rejected(&fixture.verify(&identifier, "right horse").await),
        Some(CredentialRejectionReason::MalformedIdentifier)
    );
    assert_eq!(
        rejected(
            &fixture
                .verify(&format!("{identifier}a"), "right horse")
                .await
        ),
        Some(CredentialRejectionReason::InvalidInput)
    );
    assert!(crate::credentials::InputBytes::try_from(0).is_err());
}

/// Saturate the hash budget: every account-dependent path stays queued
/// behind it and then takes exactly one permit; invalid input and
/// unparsable identifiers (public rules, no account can match) answer at
/// once without one.
#[tokio::test]
async fn known_and_unknown_identifiers_both_queue_for_exactly_one_hash() {
    let fixture = fixture(16, 1).await;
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
        let (_, permits) = permits(
            &fixture.verifier.hasher,
            fixture.verify(identifier, password),
        )
        .await;
        assert_eq!(permits, usize::from(hashes), "{identifier:?} {password:?}");
    }
}
