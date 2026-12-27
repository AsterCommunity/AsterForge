//! What the creation and a linked sign-in judge again (K7): the provider closed meanwhile, the
//! address taken meanwhile, no free username, an account that may not sign in.

use super::*;

/// A linked identity of an account that may not sign in: awaiting activation, disabled, or deleted
/// (O54). `AccountUnavailable`, nothing written.
pub(super) async fn a_linked_identity_of_an_unavailable_account_is_refused(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let _created = finish(&world, &profile("l1", Some("carol@mail.example"), Verified)).await;
    let carol = account_by(&world, "carol@mail.example").await;
    world
        .db
        .execute_sql(&format!(
            "UPDATE aster_forge_auth_accounts SET email_standing = 'awaiting_activation', \
             email_proven_at = NULL, registration_expires_at = created_at WHERE id = {}",
            carol.id().get()
        ))
        .await
        .expect("awaiting activation");
    assert!(
        matches!(
            finish(&world, &profile("l1", Some("carol@mail.example"), Verified)).await,
            ExternalSignIn::Rejected(ExternalRejection::AccountUnavailable)
        ),
        "awaiting activation"
    );
    world
        .db
        .execute_sql(&format!(
            "UPDATE aster_forge_auth_accounts SET status = 'disabled' WHERE id = {}",
            carol.id().get()
        ))
        .await
        .expect("disabled");
    assert!(matches!(
        finish(&world, &profile("l1", Some("carol@mail.example"), Verified)).await,
        ExternalSignIn::Rejected(ExternalRejection::AccountUnavailable)
    ));
    world
        .db
        .execute_sql(&format!(
            "UPDATE aster_forge_auth_accounts SET status = 'active', deleted_at = created_at \
             WHERE id = {}",
            carol.id().get()
        ))
        .await
        .expect("deleted");
    assert!(
        matches!(
            finish(&world, &profile("l1", Some("carol@mail.example"), Verified)).await,
            ExternalSignIn::Rejected(ExternalRejection::AccountUnavailable)
        ),
        "O54: a deleted account"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The creation is its own transaction after the judgement: it locks the provider again and
/// judges again (O47), so a provider closed meanwhile creates nothing.
pub(super) async fn the_creation_judges_again(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = Arc::new(world_on(db).await);
    let (reached, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    *world.product.0.pause.lock().expect("pause") = Some((reached.clone(), release.clone()));
    let callback = callback(&world, PROVIDER).await;
    let create = tokio::spawn({
        let world = world.clone();
        async move {
            world
                .flows
                .finish_callback(
                    callback,
                    &profile("c1", Some("dana@mail.example"), Verified),
                    &"c1",
                )
                .await
        }
    });
    // Paused in the creation, before its second provider lock.
    reached.notified().await;
    set_policy(&world, |policy| policy.registration_open = false);
    release.notify_one();
    assert!(matches!(
        create.await.expect("create").expect("an answer").answer,
        ExternalSignIn::Rejected(ExternalRejection::ProviderChanged)
    ));
    assert!(
        world
            .accounts
            .find_by_email_in(
                &world.db,
                &NormalizedEmail::parse("dana@mail.example").expect("email")
            )
            .await
            .expect("find")
            .is_none(),
        "rolled back"
    );
    assert_eq!(links_of(&world, "c1").await, 0);
    world.db.clone().close().await.expect("close");
    database.cleanup().await;
}

/// The address taken between the judgement and the creation: the creation finds it taken and
/// judges the address again as the judgement does (m1): its owner is asked to sign in and link,
/// and an address now outside the domain list is refused.
pub(super) async fn a_taken_address_is_judged_again(backend: Backend) {
    use aster_forge_db::testing::interleave::Scenario;
    let (database, db) = backend.open().await;
    let world = Arc::new(world_on(db).await);
    let cases: [(&str, &str, i64, bool); 2] = [
        ("t1", "hal@mail.example", 3, false),
        ("t2", "ivy@mail.example", 4, true),
    ];
    for (subject, address, owner, close_domains) in cases {
        let flow = callback(&world, PROVIDER).await;
        let scenario = Scenario::new();
        let judged = scenario.arm("external_auth.create.judged").expect("arm");
        let create = scenario.spawn("create", {
            let world = world.clone();
            let claims = profile(subject, Some(address), Verified);
            async move { world.flows.finish_callback(flow, &claims, &"create").await }
        });
        let paused = judged.reached().await.expect("judged a creation");
        world
            .db
            .execute_sql(&format!(
                "UPDATE aster_forge_auth_accounts SET email = '{address}' WHERE id = {owner}"
            ))
            .await
            .expect("the address taken");
        if close_domains {
            set_policy(&world, |policy| {
                policy.allowed_domains = Some(vec!["corp.example".to_owned()]);
            });
        }
        paused.release();
        let answer = create
            .join()
            .await
            .expect("create")
            .expect("an answer")
            .answer;
        let expected = if close_domains {
            matches!(
                answer,
                ExternalSignIn::Rejected(ExternalRejection::DomainNotAllowed)
            )
        } else {
            matches!(answer, ExternalSignIn::SignInToLink { .. })
        };
        assert!(expected, "{subject}: {answer:?}");
        assert_eq!(links_of(&world, subject).await, 0);
        set_policy(&world, |policy| policy.allowed_domains = None);
    }
    world.db.clone().close().await.expect("close");
    database.cleanup().await;
}

/// No free username: the creation tries the claims' name, then names with a suffix (none fit a
/// five-character policy), and answers "try again" with nothing written (O53).
pub(super) async fn exhausted_usernames_answer_try_again(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_with(db, UsernamePolicy::new(4, 5, "-_"), Arc::new(SystemClock)).await;
    world
        .db
        .execute_sql("UPDATE aster_forge_auth_accounts SET username = 'alice' WHERE id = 1")
        .await
        .expect("alice taken");
    assert!(matches!(
        finish(&world, &profile("u1", Some("erin@mail.example"), Verified)).await,
        ExternalSignIn::Rejected(ExternalRejection::TryAgain)
    ));
    assert!(world.product.0.created.lock().expect("created").is_empty());
    assert_eq!(links_of(&world, "u1").await, 0);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// No address, an unverified one, a Microsoft or QQ "verified" one, or creation after mail: the
/// mail step, which keeps only an address the provider vouches for. An address an account has:
/// sign in to link. Outside the domain list or
/// registration closed: refused. Nothing is created or linked in any of these.
pub(super) async fn a_new_identity_is_judged(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let verify =
        |signed: &ExternalSignIn| matches!(signed, ExternalSignIn::VerificationRequired { .. });
    assert!(verify(
        &finish(&world, &profile("n1", None, Unverified)).await
    ));
    assert!(verify(
        &finish(&world, &profile("n2", Some("n2@mail.example"), Unverified)).await
    ));
    set_policy(&world, |policy| {
        policy.kind = ExternalAuthProviderKind::Microsoft;
    });
    assert!(verify(
        &finish(&world, &profile("n3", Some("n3@mail.example"), Verified)).await
    ));
    assert_eq!(
        pending_email_of(&world, "n3").await,
        None,
        "m2: the raw verified flag is never kept"
    );
    assert!(verify(
        &finish(&world, &profile("n3a", Some("n3a@corp.example"), Verified)).await
    ));
    assert_eq!(
        pending_email_of(&world, "n3a").await,
        None,
        "m2: not in an authoritative domain either, without a trusted tenant's member"
    );
    set_policy(&world, |policy| policy.kind = ExternalAuthProviderKind::Qq);
    assert!(verify(
        &finish(&world, &profile("n3q", Some("n3q@mail.example"), Verified)).await
    ));
    assert_eq!(
        pending_email_of(&world, "n3q").await,
        None,
        "QQ never verifies"
    );
    set_policy(&world, |policy| {
        policy.kind = ExternalAuthProviderKind::Oidc;
        policy.account_creation = AccountCreation::AfterMailConfirmation;
    });
    assert!(verify(
        &finish(&world, &profile("n4", Some("n4@mail.example"), Verified)).await
    ));
    assert_eq!(
        pending_email_of(&world, "n4").await.as_deref(),
        Some("n4@mail.example"),
        "a vouched address is kept"
    );
    set_policy(&world, |policy| {
        policy.account_creation = AccountCreation::Immediate;
    });
    assert!(matches!(
        finish(&world, &profile("n5", Some("user5@example.com"), Verified)).await,
        ExternalSignIn::SignInToLink { .. }
    ));
    assert_eq!(links_of(&world, "n5").await, 0, "O46: nothing is linked");
    set_policy(&world, |policy| {
        policy.allowed_domains = Some(vec!["corp.example".to_owned()]);
    });
    assert!(matches!(
        finish(&world, &profile("n8", Some("n8@mail.example"), Verified)).await,
        ExternalSignIn::Rejected(ExternalRejection::DomainNotAllowed)
    ));
    set_policy(&world, |policy| {
        policy.allowed_domains = None;
        policy.registration_open = false;
    });
    assert!(matches!(
        finish(&world, &profile("n7", Some("n7@mail.example"), Verified)).await,
        ExternalSignIn::Rejected(ExternalRejection::RegistrationClosed)
    ));
    assert!(world.product.0.created.lock().expect("created").is_empty());
    for subject in ["n1", "n2", "n3", "n4", "n5", "n7", "n8"] {
        assert_eq!(
            links_of(&world, subject).await,
            0,
            "{subject}: nothing linked"
        );
    }
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Without mail configured, a sign-in that would need the mail step is refused before a pending
/// flow is stored: an unvouched or missing address, and a vouched one under creation after mail.
/// Immediate creation and the link page need no mail and still go through.
pub(super) async fn mail_unavailable_refuses_before_pending(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    set_policy(&world, |policy| {
        policy.mail = MailAvailability::Unavailable;
    });
    for (subject, email, verification) in [
        ("m1", None, Unverified),
        ("m2", Some("mara@mail.example"), Unverified),
    ] {
        let answer = finish(&world, &profile(subject, email, verification)).await;
        assert!(
            matches!(
                answer,
                ExternalSignIn::Rejected(ExternalRejection::MailUnavailable)
            ),
            "{subject}: {answer:?}"
        );
        assert_eq!(
            pending_flows_of(&world, subject).await,
            0,
            "{subject}: no pending flow"
        );
    }
    set_policy(&world, |policy| {
        policy.account_creation = AccountCreation::AfterMailConfirmation;
    });
    assert!(matches!(
        finish(&world, &profile("m3", Some("nina@mail.example"), Verified)).await,
        ExternalSignIn::Rejected(ExternalRejection::MailUnavailable)
    ));
    assert_eq!(pending_flows_of(&world, "m3").await, 0, "no pending flow");
    set_policy(&world, |policy| {
        policy.account_creation = AccountCreation::Immediate;
    });
    assert!(matches!(
        finish(&world, &profile("m4", Some("olga@mail.example"), Verified)).await,
        ExternalSignIn::SignedIn {
            how: SignedInHow::Created,
            ..
        }
    ));
    assert!(matches!(
        finish(&world, &profile("m5", Some("user5@example.com"), Verified)).await,
        ExternalSignIn::SignInToLink { .. }
    ));
    assert_eq!(
        pending_flows_of(&world, "m5").await,
        1,
        "the link page needs no mail"
    );
    assert_eq!(world.product.0.created.lock().expect("created").len(), 1);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Registration closed refuses the mail step's sign-in at the callback, before a pending flow is
/// stored; a vouched address with an existing account still goes to the link page.
pub(super) async fn registration_closed_refuses_the_mail_step_early(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    set_policy(&world, |policy| policy.registration_open = false);
    for (subject, email, verification) in [
        ("c1", None, Unverified),
        ("c2", Some("pia@mail.example"), Unverified),
    ] {
        let answer = finish(&world, &profile(subject, email, verification)).await;
        assert!(
            matches!(
                answer,
                ExternalSignIn::Rejected(ExternalRejection::RegistrationClosed)
            ),
            "{subject}: {answer:?}"
        );
        assert_eq!(
            pending_flows_of(&world, subject).await,
            0,
            "{subject}: no pending flow"
        );
    }
    assert!(matches!(
        finish(&world, &profile("c3", Some("user5@example.com"), Verified)).await,
        ExternalSignIn::SignInToLink { .. }
    ));
    assert_eq!(pending_flows_of(&world, "c3").await, 1);
    assert!(world.product.0.created.lock().expect("created").is_empty());
    world.db.close().await.expect("close");
    database.cleanup().await;
}
