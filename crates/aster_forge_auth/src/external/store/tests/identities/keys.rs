//! Identity keys are exact (byte-wise) and their lengths are limited.

use super::*;

/// Keys compare byte for byte on every backend: case and a trailing space make distinct
/// identities (`MySQL`'s default collation would merge them).
pub(super) async fn identity_keys_are_exact(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (store, _) = stores(&db, clock.clone()).await;
    let upper = linked(&db, &store, ALICE, GITHUB, (ISSUER, "AbC")).await;
    let lower = linked(&db, &store, BOB, GITHUB, (ISSUER, "abc")).await;
    let spaced = linked(&db, &store, CAROL, GITHUB, (ISSUER, "abc ")).await;
    let other_issuer = linked(
        &db,
        &store,
        ALICE,
        MIRROR,
        ("https://ACCOUNTS.example.com", "abc"),
    )
    .await;
    assert_eq!(find(&store, (ISSUER, "AbC")).await, Some(upper));
    assert_eq!(find(&store, (ISSUER, "abc")).await, Some(lower));
    assert_eq!(find(&store, (ISSUER, "abc ")).await, Some(spaced));
    assert_eq!(
        find(&store, ("https://ACCOUNTS.example.com", "abc")).await,
        Some(other_issuer)
    );
    assert_eq!(find(&store, (ISSUER, "ABC")).await, None);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The namespace holds 512 bytes and the subject 255 on every backend (the longest key fits
/// `MySQL`'s index); one byte more, an empty value or a control character is refused before any
/// write.
pub(super) async fn key_lengths_are_limited(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = SecondsClock::at(T0);
    let (store, _) = stores(&db, clock.clone()).await;
    // Multi-byte characters: the limit is in bytes, which every backend's column holds.
    let namespace_512 = format!("https://{}", "é".repeat(252));
    assert_eq!(namespace_512.len(), 512);
    let subject_255 = format!("{}x", "é".repeat(127));
    assert_eq!(subject_255.len(), 255);
    for (account, provider, namespace, subject) in [
        (
            AccountId::new(1),
            ProviderId::new(11),
            &"n".repeat(511),
            "s",
        ),
        (AccountId::new(2), ProviderId::new(12), &namespace_512, "s"),
        (
            AccountId::new(3),
            ProviderId::new(13),
            &namespace_512,
            &"s".repeat(254),
        ),
        (
            AccountId::new(4),
            ProviderId::new(14),
            &namespace_512,
            subject_255.as_str(),
        ),
    ] {
        let identity = linked(&db, &store, account, provider, (namespace, subject)).await;
        assert_eq!(find(&store, (namespace, subject)).await, Some(identity));
    }
    let too_long = |field, max_bytes| ExternalAuthStoreError::InvalidEntry {
        field,
        problem: ExternalAuthFieldProblem::TooLong { max_bytes },
    };
    for (namespace, subject, expected) in [
        (
            "n".repeat(513),
            "s".to_owned(),
            too_long(ExternalAuthField::IdentityNamespace, 512),
        ),
        (
            "n".to_owned(),
            "s".repeat(256),
            too_long(ExternalAuthField::IdentitySubject, 255),
        ),
    ] {
        let error = link(
            &db,
            &store,
            ALICE,
            GITHUB,
            (&namespace, &subject),
            ProfileSnapshot::default(),
        )
        .await
        .expect_err("too long");
        assert_eq!(error.to_string(), expected.to_string());
    }
    for (field, value) in [
        (ExternalAuthField::IdentityNamespace, ""),
        (ExternalAuthField::IdentityNamespace, "issuer\0"),
        (ExternalAuthField::IdentitySubject, "sub\n"),
    ] {
        let error = if field == ExternalAuthField::IdentityNamespace {
            IdentityNamespace::new(value).expect_err("refused")
        } else {
            IdentitySubject::new(value).expect_err("refused")
        };
        assert!(
            matches!(error, ExternalAuthStoreError::InvalidEntry { field: refused, .. } if refused == field),
            "{error}"
        );
    }
    let error = link(
        &db,
        &store,
        ALICE,
        GITHUB,
        (ISSUER, "s"),
        ProfileSnapshot {
            email: Some(&"e".repeat(256)),
            display_name: None,
        },
    )
    .await
    .expect_err("snapshot too long");
    assert_eq!(
        error.to_string(),
        too_long(ExternalAuthField::Email, 255).to_string()
    );
    assert_eq!(row_count(&db).await, 4, "refused links wrote nothing");
    db.close().await.expect("close");
    database.cleanup().await;
}
