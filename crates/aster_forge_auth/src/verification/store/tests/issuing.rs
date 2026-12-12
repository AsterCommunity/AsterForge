//! Issuing links and codes: single use, superseding and binding to purpose and subject.

use super::*;

/// The set creates the table, the store connects, and a rerun changes nothing. Without the set
/// the store refuses to connect, naming the table and the domain, and nothing is created.
pub(super) async fn the_set_makes_the_store_ready(backend: Backend) {
    let (database, db) = backend.open().await;
    let ready = run_product_migrations::<NoProduct>(
        &db,
        ForgeMigrations::new(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("no domain");
    let error = VerificationTokenStore::connect(&ready, key()).expect_err("not extended");
    assert_eq!(error.domain(), &VERIFICATION_DOMAIN);
    assert_eq!(error.unverified(), [SchemaGap::Table(TABLE)]);
    assert!(
        error
            .to_string()
            .contains("extend `com.astercosm.forge.auth`'s migrations"),
        "{error}"
    );
    assert!(!has_table(&db).await);

    let ready = migrate(&db, Arc::new(aster_forge_utils::time::SystemClock))
        .await
        .expect("migrate");
    let tables: Vec<_> = ready
        .tables()
        .iter()
        .map(aster_forge_db::schema::TableSpec::table)
        .collect();
    for table in [TABLE, "aster_forge_auth_verification_cooldowns"] {
        assert!(tables.contains(&table), "{table} in {tables:?}");
    }
    assert_eq!(
        <VerificationTokenStore as ForgeStore>::DOMAIN,
        VERIFICATION_DOMAIN
    );
    let store = VerificationTokenStore::connect(&ready, key()).expect("store");
    seed_accounts(&db, &[ALICE]).await;
    issue_link(&db, &store, ALICE, &RESET, None).await;
    let rerun = migrate(&db, Arc::new(aster_forge_utils::time::SystemClock))
        .await
        .expect("rerun");
    VerificationTokenStore::connect(&rerun, key()).expect("store again");
    assert_eq!(row_count(&db).await, 1, "the rerun kept the data");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A link round-trips with its target and binding, and is consumed once; no column holds the
/// secret.
pub(super) async fn links_are_single_use_and_never_stored(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let target = VerificationTarget::new("new@example.com")
        .and_then(|target| target.with_binding("old@example.com"))
        .expect("target");
    let issued = issue_link(&db, &store, ALICE, &EMAIL_CHANGE, Some(&target)).await;
    assert_eq!(issued.expires_at(), at(T0 + 600));
    let secret = issued.secret().expose().to_owned();
    for text in stored_text(&db).await {
        assert!(!text.contains(&secret), "the secret is stored: {text}");
    }
    assert_eq!(format!("{:?}", issued.secret()), "LinkSecret(..)");
    assert!(!format!("{issued:?}").contains(&secret));

    let pending = live_row(&store, &EMAIL_CHANGE, &account_subject(&db, ALICE).await)
        .await
        .expect("a live link");
    assert_eq!(pending.kind, LINK);
    assert_eq!(pending.token_hash, issued.secret().hash());
    assert_eq!(pending.attempts_left, 1);
    assert_eq!(
        VerificationTarget::stored(pending.target, pending.binding),
        Some(target.clone())
    );

    clock.advance(5);
    let record = confirm_link(&db, &store, &EMAIL_CHANGE, &secret)
        .await
        .expect("consumed");
    assert_eq!(record.purpose, EMAIL_CHANGE);
    assert_eq!(record.subject.account(), Some(ALICE));
    assert_eq!(record.target.as_ref(), Some(&target));
    assert_eq!(secret_of(&store, &record), secret, "the issue mailed");
    assert_eq!(record.issued_at, at(T0));
    assert_eq!(record.expires_at, at(T0 + 600));
    assert!(
        confirm_link(&db, &store, &EMAIL_CHANGE, &secret)
            .await
            .is_none(),
        "used once"
    );
    assert!(
        live_row(&store, &EMAIL_CHANGE, &record.subject)
            .await
            .is_none()
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A code is stored keyed and bound (never its digits or their plain SHA-256), and is accepted
/// once.
#[cfg(feature = "mfa")]
pub(super) async fn codes_are_keyed_and_single_use(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let target = code_target();
    let issued = as_account!(&db, ALICE, |subject, token| store.reissue_code_in(
        token,
        &EMAIL_CODE,
        &subject,
        &target,
        policy(5)
    ))
    .expect("issue code")
    .expect("a new target");
    let code = issued.code().to_owned();
    assert_eq!(code.len(), 6);
    assert_eq!(
        format!("{issued:?}"),
        format!("IssuedCode {{ expires_at: {:?}, .. }}", issued.expires_at()),
        "Debug shows the expiry only"
    );
    let alice = account_subject(&db, ALICE).await;
    let expected = aster_forge_crypto::bytes_to_hex(
        aster_forge_crypto::hmac_sign(
            aster_forge_crypto::HmacAlgorithm::Sha256,
            &master('k').derive_subkey(crate::verification::CODE_HASH_KEY_LABEL)[..],
            format!("code\n{}\n{}\n{code}", EMAIL_CODE.as_str(), alice.as_str()).as_bytes(),
        )
        .expect("hmac")
        .as_bytes(),
    );
    assert_eq!(
        stored_hash(&db, &alice, &EMAIL_CODE).await,
        expected,
        "the HMAC under the code key over purpose, subject and code"
    );
    assert_ne!(expected, aster_forge_crypto::sha256_hex(code.as_bytes()));
    for text in stored_text(&db).await {
        assert_ne!(text, code, "the code is stored in clear");
    }
    let CodeVerdict::Accepted(record) = consume_code(&db, &store, ALICE, &code).await else {
        panic!("the right code is accepted");
    };
    assert_eq!(record.target.as_ref(), Some(&target), "the code's target");
    assert_eq!(
        consume_code(&db, &store, ALICE, &code).await,
        CodeVerdict::Rejected,
        "used once"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A new issue supersedes at once (a link once more than half its lifetime has gone, a code
/// always): the old link and code stop verifying, a link found before the re-issue consumes
/// nothing, and a token of the other kind replaces either.
pub(super) async fn issuing_again_supersedes(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;

    let first = issue_link(&db, &store, ALICE, &RESET, None).await;
    let first_secret = first.secret().clone();
    let found_first = store
        .find_link(&RESET, &first_secret)
        .await
        .expect("find")
        .expect("live");
    // More than half of the first link's lifetime has gone: a new link supersedes it.
    clock.advance(301);
    let second = issue_link(&db, &store, ALICE, &RESET, None).await;
    assert_ne!(first.secret().expose(), second.secret().expose());
    assert_eq!(second.mailing(), Mailing::New, "a new issue");
    assert!(
        store
            .find_link(&RESET, &first_secret)
            .await
            .expect("find")
            .is_none(),
        "the old link stopped verifying"
    );
    // Found before the re-issue: the fence refuses it, and the new link is untouched.
    let fenced = as_account!(&db, ALICE, |_subject, token| store
        .consume_link_in(token, found_first))
    .expect("consume");
    assert!(fenced.is_none(), "a found link does not consume a re-issue");
    assert!(
        confirm_link(&db, &store, &RESET, second.secret().expose())
            .await
            .is_some()
    );

    #[cfg(feature = "mfa")]
    {
        let first_code = issue_code(&db, &store, ALICE, 5).await;
        let second_code = issue_code(&db, &store, ALICE, 5).await;
        assert_ne!(
            second_code.code(),
            first_code.code(),
            "a new code never repeats the superseded one"
        );
        assert_eq!(
            consume_code(&db, &store, ALICE, first_code.code()).await,
            CodeVerdict::Rejected,
            "the old code stopped verifying"
        );
        assert!(matches!(
            consume_code(&db, &store, ALICE, second_code.code()).await,
            CodeVerdict::Accepted(_)
        ));

        // A link and a code of one purpose and subject replace each other.
        let link = as_account!(&db, ALICE, |subject, token| mail_link(
            &store,
            token,
            &EMAIL_CODE,
            &subject,
            None,
            ttl(600)
        ))
        .expect("link");
        let code = issue_code(&db, &store, ALICE, 5).await;
        assert!(
            store
                .find_link(&EMAIL_CODE, link.secret())
                .await
                .expect("find")
                .is_none(),
            "a code replaced the link"
        );
        as_account!(&db, ALICE, |subject, token| mail_link(
            &store,
            token,
            &EMAIL_CODE,
            &subject,
            None,
            ttl(600)
        ))
        .expect("link");
        assert_eq!(
            consume_code(&db, &store, ALICE, code.code()).await,
            CodeVerdict::Rejected,
            "a link replaced the code"
        );
    }
    db.close().await.expect("close");
    database.cleanup().await;
}

/// After consumption, issuing again gives a working token.
pub(super) async fn a_consumed_token_is_issued_again(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let first = issue_link(&db, &store, ALICE, &RESET, None).await;
    assert!(
        confirm_link(&db, &store, &RESET, first.secret().expose())
            .await
            .is_some()
    );
    clock.advance(1);
    let again = issue_link(&db, &store, ALICE, &RESET, None).await;
    assert_eq!(
        again.mailing(),
        Mailing::New,
        "a consumed link is never mailed again"
    );
    let record = confirm_link(&db, &store, &RESET, again.secret().expose())
        .await
        .expect("the new link works");
    assert_eq!(record.issued_at, at(T0 + 1));
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Tokens verify only for their purpose and subject; a refusal for another subject spends
/// nothing of the right subject's code.
pub(super) async fn purpose_and_subject_bind_tokens(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let link = issue_link(&db, &store, ALICE, &RESET, None).await;
    assert!(
        store
            .find_link(&EMAIL_CHANGE, link.secret())
            .await
            .expect("find")
            .is_none(),
        "another purpose"
    );
    #[cfg(feature = "mfa")]
    {
        let code = issue_code(&db, &store, ALICE, 1).await;
        assert_eq!(
            consume_code(&db, &store, BOB, code.code()).await,
            CodeVerdict::Rejected,
            "another subject"
        );
        let other_purpose = as_account!(&db, ALICE, |subject, token| store
            .consume_account_code_in(token, &RESET, &subject, code.code()))
        .expect("consume");
        assert_eq!(other_purpose, CodeVerdict::Rejected, "another purpose");
        assert!(
            matches!(
                consume_code(&db, &store, ALICE, code.code()).await,
                CodeVerdict::Accepted(_)
            ),
            "the single attempt was not spent by the other subject or purpose"
        );
    }
    db.close().await.expect("close");
    database.cleanup().await;
}
