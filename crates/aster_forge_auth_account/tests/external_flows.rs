//! External sign-in account flows against an `SQLite` product. The provider
//! driver is replaced by fixed authorization starts and profiles.

mod support;

use std::sync::atomic::Ordering;
use std::time::Duration;

use aster_forge_auth::CredentialAttempt;
use aster_forge_auth_account::{
    AccountProvisioning, AllowedDomains, EmailRequirement, ExternalProviderPolicy,
    ExternalRejection, ExternalSignIn, LinkedIdentity, LoginCallback, LoginStarted, PasswordLink,
    PendingLink, ProviderStatus, VerifiedEmailLinking,
};
use aster_forge_db::DbError;
use aster_forge_db::external_auth::{FlowHash, IdentityHash};
use aster_forge_db::interleave::Scenario;
use aster_forge_db::transaction::with_transaction;
use aster_forge_external_auth::{ExternalAuthAuthorizationStart, ExternalAuthProfile};
use support::{Product, addr, product};

const NAMESPACE: &str = "https://github.com";

fn provider() -> ExternalProviderPolicy {
    ExternalProviderPolicy {
        key: "github".into(),
        status: ProviderStatus::Enabled,
        provisioning: AccountProvisioning::AfterMailVerification,
        verified_email_linking: VerifiedEmailLinking::Off,
        email_requirement: EmailRequirement::Optional,
        allowed_domains: AllowedDomains::any(),
    }
}

fn start(state: &str) -> ExternalAuthAuthorizationStart {
    ExternalAuthAuthorizationStart {
        authorization_url: format!("https://provider.example/authorize?state={state}"),
        state: state.into(),
        nonce: Some("nonce-1".into()),
        pkce_verifier: Some("verifier-1".into()),
    }
}

fn profile(subject: &str, email: Option<&str>, verified: bool) -> ExternalAuthProfile {
    ExternalAuthProfile {
        identity_namespace: NAMESPACE.into(),
        subject: subject.into(),
        email: email.map(str::to_string),
        email_verified: verified,
        display_name: Some("Alice".into()),
        preferred_username: Some("alice".into()),
    }
}

async fn start_flow(p: &Product, provider: &ExternalProviderPolicy, state: &str) -> LoginStarted {
    p.external
        .start_login(
            provider,
            start(state),
            "https://app.example/callback",
            Some("/files"),
        )
        .await
        .unwrap()
        .unwrap()
}

async fn take_callback(p: &Product, state: &str, browser: &str) -> LoginCallback {
    p.external
        .begin_callback(state, browser)
        .await
        .unwrap()
        .expect("live login flow")
}

/// Runs a whole sign-in for `profile` and returns the resolution and the
/// browser secret.
async fn sign_in(
    p: &Product,
    provider: &ExternalProviderPolicy,
    state: &str,
    profile: &ExternalAuthProfile,
) -> (ExternalSignIn<i64>, String) {
    let started = start_flow(p, provider, state).await;
    let browser = started.browser_secret.expose().to_string();
    let callback = take_callback(p, state, &browser).await;
    let resolution = p
        .external
        .finish_callback(provider, callback, profile)
        .await
        .unwrap();
    (resolution, browser)
}

async fn complete(
    p: &Product,
    provider: &ExternalProviderPolicy,
    pending: &PendingLink,
    browser: &str,
    account: i64,
) -> Result<bool, ExternalRejection> {
    let refused = std::sync::Mutex::new(None);
    let result: Result<bool, DbError> = with_transaction(&p.db, async |txn| {
        match p
            .external
            .complete_pending_link(txn, provider, pending, browser, &account)
            .await
            .unwrap()
        {
            Ok(linked) => Ok(matches!(linked, LinkedIdentity::Created(_))),
            // Roll back on refusal, as documented.
            Err(rejection) => {
                *refused.lock().unwrap() = Some(rejection);
                Err(DbError::database_operation("refused"))
            }
        }
    })
    .await;
    result.map_err(|_| refused.lock().unwrap().take().expect("a refusal"))
}

// ---- start and callback ----------------------------------------------------

#[tokio::test]
async fn starting_validates_the_provider_and_the_return_path() {
    let p = product().await;
    let disabled = ExternalProviderPolicy {
        status: ProviderStatus::Disabled,
        ..provider()
    };
    assert_eq!(
        p.external
            .start_login(&disabled, start("s"), "https://app/cb", None)
            .await
            .unwrap()
            .unwrap_err(),
        ExternalRejection::ProviderUnavailable
    );
    for bad in ["//evil.example", "https://evil.example", "files", "/a\\b"] {
        assert_eq!(
            p.external
                .start_login(&provider(), start("s"), "https://app/cb", Some(bad))
                .await
                .unwrap()
                .unwrap_err(),
            ExternalRejection::FlowInvalid,
            "{bad}"
        );
    }
    let started = p
        .external
        .start_login(&provider(), start("s"), "https://app/cb", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        started.max_age,
        Duration::from_mins(35),
        "the login TTL plus the pending-flow TTL: a pending flow created at the \
         last moment of the sign-in still has its cookie"
    );
    assert!(!format!("{started:?}").contains(started.browser_secret.expose()));
    let callback = take_callback(&p, "s", started.browser_secret.expose()).await;
    assert_eq!(callback.return_path(), "/");
}

#[tokio::test]
async fn callbacks_are_single_use_browser_bound_and_expire() {
    let p = product().await;
    let started = start_flow(&p, &provider(), "state-1").await;
    let browser = started.browser_secret.expose().to_string();
    assert!(
        p.external
            .begin_callback("state-1", "other")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        p.external
            .begin_callback("state-2", &browser)
            .await
            .unwrap()
            .is_none()
    );
    p.clock.advance(5 * 60);
    assert!(
        p.external
            .begin_callback("state-1", &browser)
            .await
            .unwrap()
            .is_none(),
        "expired exactly at its TTL"
    );

    let started = start_flow(&p, &provider(), "state-3").await;
    let browser = started.browser_secret.expose().to_string();
    let callback = take_callback(&p, "state-3", &browser).await;
    assert_eq!(callback.provider_key(), "github");
    assert_eq!(callback.return_path(), "/files");
    let driver = callback.driver_callback("code-1".into());
    assert_eq!(driver.code, "code-1");
    assert_eq!(driver.nonce.as_deref(), Some("nonce-1"));
    assert_eq!(driver.pkce_verifier.as_deref(), Some("verifier-1"));
    assert_eq!(driver.redirect_uri, "https://app.example/callback");
    assert!(
        p.external
            .begin_callback("state-3", &browser)
            .await
            .unwrap()
            .is_none(),
        "single use"
    );
}

#[tokio::test]
async fn the_callback_must_resolve_under_the_flows_own_enabled_provider() {
    let p = product().await;
    let started = start_flow(&p, &provider(), "s1").await;
    let callback = take_callback(&p, "s1", started.browser_secret.expose()).await;
    let other = ExternalProviderPolicy {
        key: "google".into(),
        ..provider()
    };
    assert!(matches!(
        p.external
            .finish_callback(&other, callback, &profile("1", None, false))
            .await
            .unwrap(),
        ExternalSignIn::Rejected(ExternalRejection::ProviderUnavailable)
    ));
    let started = start_flow(&p, &provider(), "s2").await;
    let callback = take_callback(&p, "s2", started.browser_secret.expose()).await;
    let disabled = ExternalProviderPolicy {
        status: ProviderStatus::Disabled,
        ..provider()
    };
    assert!(matches!(
        p.external
            .finish_callback(&disabled, callback, &profile("1", None, false))
            .await
            .unwrap(),
        ExternalSignIn::Rejected(ExternalRejection::ProviderUnavailable)
    ));
}

// ---- resolution ------------------------------------------------------------

#[tokio::test]
async fn a_linked_identity_signs_its_account_in() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    let auto = ExternalProviderPolicy {
        verified_email_linking: VerifiedEmailLinking::OfferLink,
        ..provider()
    };
    let (resolution, browser) = sign_in(
        &p,
        &auto,
        "s1",
        &profile("1001", Some("alice@example.com"), true),
    )
    .await;
    let ExternalSignIn::LinkPending {
        account, pending, ..
    } = resolution
    else {
        panic!("{resolution:?}");
    };
    assert_eq!(account, 1);
    assert_eq!(complete(&p, &auto, &pending, &browser, 1).await, Ok(true));

    // Any later sign-in of the identity, whatever its email now says.
    let (resolution, _) = sign_in(&p, &provider(), "s2", &profile("1001", None, false)).await;
    assert!(matches!(
        resolution,
        ExternalSignIn::SignedIn { account: 1, .. }
    ));
    let identities = p.external.linked_identities(&1).await.unwrap();
    assert_eq!(identities.len(), 1);
    assert!(identities[0].last_login_at.is_some());
}

/// A provider-verified address that an account confirmed is a pending link
/// with auto-link (completed only by the account's full authentication), and
/// a verification step without it. Nothing is linked or signed in by the
/// callback.
#[tokio::test]
async fn a_verified_address_of_an_existing_account_never_signs_in_by_itself() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    let auto = ExternalProviderPolicy {
        verified_email_linking: VerifiedEmailLinking::OfferLink,
        ..provider()
    };
    let (resolution, _) = sign_in(
        &p,
        &auto,
        "s1",
        &profile("1001", Some(" Alice@Example.com "), true),
    )
    .await;
    assert!(matches!(
        resolution,
        ExternalSignIn::LinkPending { account: 1, .. }
    ));
    assert_eq!(p.external.linked_identities(&1).await.unwrap(), []);

    let (resolution, _) = sign_in(
        &p,
        &provider(),
        "s2",
        &profile("1001", Some("alice@example.com"), true),
    )
    .await;
    assert!(matches!(
        resolution,
        ExternalSignIn::VerificationRequired { .. }
    ));

    // An unverified provider address is no evidence at all.
    let (resolution, _) = sign_in(
        &p,
        &auto,
        "s3",
        &profile("1001", Some("alice@example.com"), false),
    )
    .await;
    assert!(matches!(
        resolution,
        ExternalSignIn::VerificationRequired { .. }
    ));
    // An unconfirmed local registration owns nothing.
    p.add_account(2, "bob@example.com", false, true).await;
    let (resolution, _) = sign_in(
        &p,
        &auto,
        "s4",
        &profile("2002", Some("bob@example.com"), true),
    )
    .await;
    assert!(matches!(
        resolution,
        ExternalSignIn::VerificationRequired { .. }
    ));
}

#[tokio::test]
async fn auto_provisioning_creates_and_links_or_falls_back_to_verification() {
    let p = product().await;
    let provisioning = ExternalProviderPolicy {
        provisioning: AccountProvisioning::Automatic,
        ..provider()
    };
    let (resolution, _) = sign_in(
        &p,
        &provisioning,
        "s1",
        &profile("1001", Some("New@Example.com"), true),
    )
    .await;
    let ExternalSignIn::Provisioned {
        account,
        return_path,
    } = resolution
    else {
        panic!("{resolution:?}");
    };
    assert_eq!(return_path, "/files");
    assert_eq!(p.account(account).await.unwrap().0, "new@example.com");
    assert_eq!(
        p.external.linked_identities(&account).await.unwrap().len(),
        1
    );

    // Without a provider-verified address, or with registration closed, the
    // identity continues through verification instead.
    let (resolution, _) = sign_in(
        &p,
        &provisioning,
        "s2",
        &profile("1002", Some("x@example.com"), false),
    )
    .await;
    assert!(matches!(
        resolution,
        ExternalSignIn::VerificationRequired { .. }
    ));
    p.external
        .ports()
        .registration_open
        .store(false, Ordering::SeqCst);
    let before = p.account_count().await;
    let (resolution, _) = sign_in(
        &p,
        &provisioning,
        "s3",
        &profile("1003", Some("y@example.com"), true),
    )
    .await;
    assert!(matches!(
        resolution,
        ExternalSignIn::VerificationRequired { .. }
    ));
    assert_eq!(p.account_count().await, before);
}

#[tokio::test]
async fn provider_email_policy_is_enforced_before_any_resolution() {
    let p = product().await;
    let strict = ExternalProviderPolicy {
        email_requirement: EmailRequirement::ProviderVerified,
        ..provider()
    };
    for (state, email) in [("s0", None), ("s1", Some("alice@example.com"))] {
        let (resolution, _) = sign_in(&p, &strict, state, &profile("1", email, false)).await;
        assert!(matches!(
            resolution,
            ExternalSignIn::Rejected(ExternalRejection::EmailRequired)
        ));
    }
    let domains = ExternalProviderPolicy {
        allowed_domains: AllowedDomains::only(["corp.example"]).unwrap(),
        provisioning: AccountProvisioning::Automatic,
        ..provider()
    };
    let (resolution, _) = sign_in(
        &p,
        &domains,
        "s2",
        &profile("2", Some("a@other.example"), true),
    )
    .await;
    assert!(matches!(
        resolution,
        ExternalSignIn::Rejected(ExternalRejection::DomainNotAllowed)
    ));
    let (resolution, _) = sign_in(
        &p,
        &domains,
        "s3",
        &profile("3", Some("a@CORP.example"), true),
    )
    .await;
    let ExternalSignIn::Provisioned { account, .. } = resolution else {
        panic!("{resolution:?}");
    };
    // A linked identity without a verified address cannot sign in while a
    // domain list applies.
    let (resolution, _) = sign_in(&p, &domains, "s4", &profile("3", None, false)).await;
    assert!(matches!(
        resolution,
        ExternalSignIn::Rejected(ExternalRejection::DomainNotAllowed)
    ));
    assert!(p.account(account).await.is_some());
}

// ---- email verification ------------------------------------------------------

async fn verification_flow(p: &Product, state: &str, subject: &str) -> (String, String) {
    let (resolution, browser) =
        sign_in(p, &provider(), state, &profile(subject, None, false)).await;
    let ExternalSignIn::VerificationRequired { flow_token, .. } = resolution else {
        panic!("{resolution:?}");
    };
    (flow_token.expose().to_string(), browser)
}

#[tokio::test]
async fn verification_requests_answer_the_same_for_every_address() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    let (token, browser) = verification_flow(&p, "s1", "1001").await;
    assert_eq!(
        p.external
            .request_email_verification(&provider(), &token, "other", &addr("alice@example.com"))
            .await
            .unwrap(),
        Err(ExternalRejection::FlowInvalid)
    );
    // A malformed address is refused at the boundary, as `InvalidEmail`.
    assert!(aster_forge_auth_account::NormalizedEmail::parse("nope").is_err());
    let domains = ExternalProviderPolicy {
        allowed_domains: AllowedDomains::only(["corp.example"]).unwrap(),
        ..provider()
    };
    assert_eq!(
        p.external
            .request_email_verification(&domains, &token, &browser, &addr("alice@example.com"))
            .await
            .unwrap(),
        Err(ExternalRejection::DomainNotAllowed)
    );
    // Registered or not: the same answer and the same port work (no account
    // lookup at all).
    let calls = p.external_calls();
    assert_eq!(
        p.external
            .request_email_verification(&provider(), &token, &browser, &addr("alice@example.com"))
            .await
            .unwrap(),
        Ok(())
    );
    let registered = p.external_calls() - calls;
    let (token2, browser2) = verification_flow(&p, "s2", "1002").await;
    let calls = p.external_calls();
    assert_eq!(
        p.external
            .request_email_verification(
                &provider(),
                &token2,
                &browser2,
                &addr("nobody@example.com")
            )
            .await
            .unwrap(),
        Ok(())
    );
    assert_eq!(p.external_calls() - calls, registered);
    assert_eq!(registered, 1, "only the mail");
    let mails = p.mails().await;
    assert_eq!(mails.len(), 2);
    assert!(
        mails
            .iter()
            .all(|mail| mail.kind == "external_email_verification")
    );
}

#[tokio::test]
async fn verification_mails_are_cooled_down_per_address_across_flows() {
    let p = product().await;
    let (token1, browser1) = verification_flow(&p, "s1", "1001").await;
    let (token2, browser2) = verification_flow(&p, "s2", "1002").await;
    for (token, browser) in [(&token1, &browser1), (&token2, &browser2)] {
        assert_eq!(
            p.external
                .request_email_verification(
                    &provider(),
                    token,
                    browser,
                    &addr("victim@example.com")
                )
                .await
                .unwrap(),
            Ok(()),
            "the same answer while cooling down"
        );
    }
    assert_eq!(p.mails().await.len(), 1);
    p.clock.advance(59);
    let _ = p
        .external
        .request_email_verification(&provider(), &token1, &browser1, &addr("victim@example.com"))
        .await
        .unwrap();
    assert_eq!(p.mails().await.len(), 1);
    p.clock.advance(1);
    let _ = p
        .external
        .request_email_verification(&provider(), &token1, &browser1, &addr("victim@example.com"))
        .await
        .unwrap();
    assert_eq!(p.mails().await.len(), 2);
}

#[tokio::test]
async fn confirming_an_owned_address_yields_only_a_pending_link() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    let (token, browser) = verification_flow(&p, "s1", "1001").await;
    let _ = p
        .external
        .request_email_verification(&provider(), &token, &browser, &addr("alice@example.com"))
        .await
        .unwrap();
    let secret = p.last_secret("external_email_verification").await;
    // Another browser cannot use the link, and does not burn it.
    assert!(matches!(
        p.external
            .confirm_email_verification(&provider(), &secret, "other")
            .await
            .unwrap(),
        ExternalSignIn::Rejected(ExternalRejection::FlowInvalid)
    ));
    let resolution = p
        .external
        .confirm_email_verification(&provider(), &secret, &browser)
        .await
        .unwrap();
    let ExternalSignIn::LinkPending {
        account, pending, ..
    } = resolution
    else {
        panic!("{resolution:?}");
    };
    assert_eq!(account, 1);
    assert_eq!(p.external.linked_identities(&1).await.unwrap(), []);
    // Replay of the mail link is refused.
    assert!(matches!(
        p.external
            .confirm_email_verification(&provider(), &secret, &browser)
            .await
            .unwrap(),
        ExternalSignIn::Rejected(ExternalRejection::FlowInvalid)
    ));
    // The link is tied to the confirmed address: it must still be the
    // account's when the full authentication completes.
    p.set_email(1, "alice2@example.com", true).await;
    assert_eq!(
        complete(&p, &provider(), &pending, &browser, 1).await,
        Err(ExternalRejection::EmailNoLongerOwned)
    );
    p.set_email(1, "alice@example.com", true).await;
    assert_eq!(
        complete(&p, &provider(), &pending, &browser, 1).await,
        Ok(true)
    );
}

#[tokio::test]
async fn confirming_an_unowned_address_provisions_or_is_refused() {
    let p = product().await;
    let (token, browser) = verification_flow(&p, "s1", "1001").await;
    let _ = p
        .external
        .request_email_verification(&provider(), &token, &browser, &addr("new@example.com"))
        .await
        .unwrap();
    let secret = p.last_secret("external_email_verification").await;
    p.external
        .ports()
        .registration_open
        .store(false, Ordering::SeqCst);
    assert!(matches!(
        p.external
            .confirm_email_verification(&provider(), &secret, &browser)
            .await
            .unwrap(),
        ExternalSignIn::Rejected(ExternalRejection::RegistrationClosed)
    ));
    // Rolled back: the link still works once registration opens.
    p.external
        .ports()
        .registration_open
        .store(true, Ordering::SeqCst);
    let resolution = p
        .external
        .confirm_email_verification(&provider(), &secret, &browser)
        .await
        .unwrap();
    let ExternalSignIn::Provisioned { account, .. } = resolution else {
        panic!("{resolution:?}");
    };
    assert_eq!(p.account(account).await.unwrap().0, "new@example.com");
    assert_eq!(
        p.external.linked_identities(&account).await.unwrap().len(),
        1
    );
}

// ---- password link -------------------------------------------------------------

#[tokio::test]
async fn a_password_link_is_only_a_first_factor() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    p.set_password(1, "right horse").await;
    let (token, browser) = verification_flow(&p, "s1", "1001").await;
    let attempt = |identifier: &'static str, password: &'static str| CredentialAttempt {
        identifier,
        password,
        source: "198.51.100.7".parse().unwrap(),
    };
    assert!(matches!(
        p.external
            .link_with_password(
                &provider(),
                &token,
                "other",
                attempt("alice@example.com", "right horse")
            )
            .await
            .unwrap(),
        PasswordLink::Rejected(ExternalRejection::FlowInvalid)
    ));
    for (identifier, password) in [
        ("alice@example.com", "wrong"),
        ("nobody@example.com", "right horse"),
    ] {
        assert!(matches!(
            p.external
                .link_with_password(&provider(), &token, &browser, attempt(identifier, password))
                .await
                .unwrap(),
            PasswordLink::InvalidCredentials(_)
        ));
    }
    let outcome = p
        .external
        .link_with_password(
            &provider(),
            &token,
            &browser,
            attempt(" Alice@Example.com", "right horse"),
        )
        .await
        .unwrap();
    let PasswordLink::LinkPending {
        account, pending, ..
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    assert_eq!(account, 1);
    assert_eq!(p.external.linked_identities(&1).await.unwrap(), []);
    assert_eq!(
        complete(&p, &provider(), &pending, &browser, 1).await,
        Ok(true)
    );
    assert_eq!(
        complete(&p, &provider(), &pending, &browser, 1).await,
        Err(ExternalRejection::FlowInvalid),
        "a pending link completes once"
    );
}

#[tokio::test]
async fn password_links_share_the_login_backoff() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    p.set_password(1, "right horse").await;
    let (token, browser) = verification_flow(&p, "s1", "1001").await;
    let attempt = |password: &'static str| CredentialAttempt {
        identifier: "alice@example.com",
        password,
        source: "198.51.100.7".parse().unwrap(),
    };
    // Failures on the local sign-in entry point, with the same verifier.
    for _ in 0..3 {
        let _ = p
            .credentials
            .verify(
                attempt("wrong"),
                |_: &aster_forge_auth_account::LoginIdentifier| async {
                    Ok::<
                        Option<aster_forge_auth_account::CredentialRecord<i64>>,
                        std::convert::Infallible,
                    >(None)
                },
            )
            .await
            .unwrap();
    }
    assert!(matches!(
        p.external
            .link_with_password(&provider(), &token, &browser, attempt("right horse"))
            .await
            .unwrap(),
        PasswordLink::Backoff {
            retry_after_seconds: 2
        }
    ));
}

// ---- completing links ------------------------------------------------------------

#[tokio::test]
async fn completion_rechecks_browser_provider_account_and_identity() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    p.add_account(2, "bob@example.com", true, true).await;
    let auto = ExternalProviderPolicy {
        verified_email_linking: VerifiedEmailLinking::OfferLink,
        ..provider()
    };
    let (resolution, browser) = sign_in(
        &p,
        &auto,
        "s1",
        &profile("1001", Some("alice@example.com"), true),
    )
    .await;
    let ExternalSignIn::LinkPending { pending, .. } = resolution else {
        panic!("{resolution:?}");
    };
    assert_eq!(
        complete(&p, &auto, &pending, "other", 1).await,
        Err(ExternalRejection::FlowInvalid)
    );
    let disabled = ExternalProviderPolicy {
        status: ProviderStatus::Disabled,
        ..auto.clone()
    };
    assert_eq!(
        complete(&p, &disabled, &pending, &browser, 1).await,
        Err(ExternalRejection::ProviderUnavailable)
    );
    p.set_active(1, false).await;
    assert_eq!(
        complete(&p, &auto, &pending, &browser, 1).await,
        Err(ExternalRejection::AccountUnavailable)
    );
    p.set_active(1, true).await;
    assert_eq!(
        complete(&p, &auto, &pending, &browser, 2).await,
        Err(ExternalRejection::LinkAccountMismatch),
        "the link was offered to alice"
    );

    // Meanwhile the identity got linked to bob through another flow.
    let (token, browser2) = verification_flow(&p, "s2", "1001").await;
    p.set_password(2, "bob pw").await;
    let PasswordLink::LinkPending { pending: bob, .. } = p
        .external
        .link_with_password(
            &provider(),
            &token,
            &browser2,
            CredentialAttempt {
                identifier: "bob@example.com",
                password: "bob pw",
                source: "198.51.100.8".parse().unwrap(),
            },
        )
        .await
        .unwrap()
    else {
        panic!("bob's password");
    };
    assert_eq!(
        complete(&p, &provider(), &bob, &browser2, 2).await,
        Ok(true)
    );
    assert_eq!(
        complete(&p, &auto, &pending, &browser, 1).await,
        Err(ExternalRejection::IdentityLinkedElsewhere)
    );
    assert_eq!(p.external.linked_identities(&1).await.unwrap(), []);
}

#[tokio::test]
async fn identities_are_listed_and_unlinked_per_account() {
    let p = product().await;
    let provisioning = ExternalProviderPolicy {
        provisioning: AccountProvisioning::Automatic,
        ..provider()
    };
    let (resolution, _) = sign_in(
        &p,
        &provisioning,
        "s1",
        &profile("1001", Some("a@example.com"), true),
    )
    .await;
    let ExternalSignIn::Provisioned { account, .. } = resolution else {
        panic!("{resolution:?}");
    };
    let hash = IdentityHash::of(NAMESPACE, "1001");
    assert!(
        !p.external
            .unlink_identity(&(account + 1), &hash)
            .await
            .unwrap()
    );
    assert!(p.external.unlink_identity(&account, &hash).await.unwrap());
    assert_eq!(p.external.linked_identities(&account).await.unwrap(), []);

    let (resolution, _) = sign_in(
        &p,
        &provisioning,
        "s2",
        &profile("1002", Some("b@example.com"), true),
    )
    .await;
    let ExternalSignIn::Provisioned { account, .. } = resolution else {
        panic!("{resolution:?}");
    };
    let removed: Result<u64, DbError> = with_transaction(&p.db, async |txn| {
        Ok(p.external.unlink_all(txn, &account).await.unwrap())
    })
    .await;
    assert_eq!(removed.unwrap(), 1);
}

#[tokio::test]
async fn expired_flows_are_cleaned_up() {
    let p = product().await;
    let _ = start_flow(&p, &provider(), "s1").await;
    let _ = verification_flow(&p, "s2", "1001").await;
    assert_eq!(p.external.delete_expired().await.unwrap(), 0);
    p.clock.advance(5 * 60);
    assert_eq!(
        p.external.delete_expired().await.unwrap(),
        2,
        "both login flows, used or not"
    );
    p.clock.advance(25 * 60);
    assert_eq!(
        p.external.delete_expired().await.unwrap(),
        1,
        "the pending flow"
    );
}

/// A pending link is offered to one account: another fully authenticated
/// account cannot complete it, and the link id survives a round trip.
#[tokio::test]
async fn only_the_offered_account_completes_a_pending_link() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    p.add_account(2, "bob@example.com", true, true).await;
    p.set_password(1, "right horse").await;
    let (token, browser) = verification_flow(&p, "s1", "1001").await;
    let PasswordLink::LinkPending { pending, .. } = p
        .external
        .link_with_password(
            &provider(),
            &token,
            &browser,
            CredentialAttempt {
                identifier: "alice@example.com",
                password: "right horse",
                source: "198.51.100.7".parse().unwrap(),
            },
        )
        .await
        .unwrap()
    else {
        panic!("alice's password");
    };
    let restored = PendingLink::parse(pending.id()).unwrap();
    assert_eq!(
        complete(&p, &provider(), &restored, &browser, 2).await,
        Err(ExternalRejection::LinkAccountMismatch)
    );
    assert_eq!(
        complete(&p, &provider(), &restored, &browser, 1).await,
        Ok(true)
    );
    // A flow nobody offered yet has no account to complete for.
    let (token, browser) = verification_flow(&p, "s2", "1002").await;
    let unoffered = PendingLink::parse(FlowHash::of(&token).as_str()).unwrap();
    assert_eq!(
        complete(&p, &provider(), &unoffered, &browser, 1).await,
        Err(ExternalRejection::LinkAccountMismatch),
        "a live flow nobody offered to this account"
    );
    assert_eq!(p.external.linked_identities(&1).await.unwrap().len(), 1);
}

/// The pending flow is judged after the account lock: a flow expiring while
/// completion waited for the lock is refused.
#[tokio::test]
async fn pending_links_expiring_during_the_lock_wait_are_refused() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    let auto = ExternalProviderPolicy {
        verified_email_linking: VerifiedEmailLinking::OfferLink,
        ..provider()
    };
    let (resolution, browser) = sign_in(
        &p,
        &auto,
        "s1",
        &profile("1001", Some("alice@example.com"), true),
    )
    .await;
    let ExternalSignIn::LinkPending { pending, .. } = resolution else {
        panic!("{resolution:?}");
    };
    p.clock.advance(30 * 60 - 1);
    p.external
        .ports()
        .lock_wait_seconds
        .store(1, Ordering::SeqCst);
    assert_eq!(
        complete(&p, &auto, &pending, &browser, 1).await,
        Err(ExternalRejection::FlowInvalid)
    );
    assert_eq!(p.external.linked_identities(&1).await.unwrap(), []);
}

/// A pending flow that started without provider-verified evidence cannot
/// continue once the provider requires it; one with that evidence can.
#[tokio::test]
async fn a_new_email_requirement_applies_to_flows_already_started() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    p.set_password(1, "right horse").await;
    let (token, browser) = verification_flow(&p, "s1", "1001").await;
    let strict = ExternalProviderPolicy {
        email_requirement: EmailRequirement::ProviderVerified,
        verified_email_linking: VerifiedEmailLinking::OfferLink,
        ..provider()
    };
    assert_eq!(
        p.external
            .request_email_verification(&strict, &token, &browser, &addr("alice@example.com"))
            .await
            .unwrap(),
        Err(ExternalRejection::EmailRequired)
    );
    assert!(matches!(
        p.external
            .link_with_password(
                &strict,
                &token,
                &browser,
                CredentialAttempt {
                    identifier: "alice@example.com",
                    password: "right horse",
                    source: "198.51.100.7".parse().unwrap(),
                },
            )
            .await
            .unwrap(),
        PasswordLink::Rejected(ExternalRejection::EmailRequired)
    ));
    // A flow carrying the provider's verified address continues.
    let (resolution, browser) = sign_in(
        &p,
        &strict,
        "s2",
        &profile("1002", Some("alice@example.com"), true),
    )
    .await;
    let ExternalSignIn::LinkPending { pending, .. } = resolution else {
        panic!("{resolution:?}");
    };
    assert_eq!(complete(&p, &strict, &pending, &browser, 1).await, Ok(true));
}

/// Provider evidence is re-checked under the current domain policy: a flow
/// that started with a provider-verified address in a domain that is no
/// longer allowed cannot continue, and a flow without provider evidence
/// cannot continue while a domain list applies (its link would be refused at
/// the next sign-in).
#[tokio::test]
async fn pending_flows_follow_the_current_domain_policy() {
    let p = product().await;
    let (resolution, browser) = sign_in(
        &p,
        &provider(),
        "s1",
        &profile("1001", Some("a@old.example"), true),
    )
    .await;
    let ExternalSignIn::VerificationRequired { flow_token, .. } = resolution else {
        panic!("{resolution:?}");
    };
    let moved = ExternalProviderPolicy {
        allowed_domains: AllowedDomains::only(["new.example"]).unwrap(),
        ..provider()
    };
    assert_eq!(
        p.external
            .request_email_verification(
                &moved,
                flow_token.expose(),
                &browser,
                &addr("a@new.example")
            )
            .await
            .unwrap(),
        Err(ExternalRejection::DomainNotAllowed)
    );
    let (token, browser) = verification_flow(&p, "s2", "1002").await;
    assert_eq!(
        p.external
            .request_email_verification(&moved, &token, &browser, &addr("b@new.example"))
            .await
            .unwrap(),
        Err(ExternalRejection::DomainNotAllowed),
        "no provider evidence while a domain list applies"
    );
}

/// While a domain list applies, an identity without a provider-verified
/// address in it is refused at the callback: no later step could complete.
#[tokio::test]
async fn a_domain_list_refuses_identities_without_evidence_at_the_callback() {
    let p = product().await;
    let domains = ExternalProviderPolicy {
        allowed_domains: AllowedDomains::only(["corp.example"]).unwrap(),
        ..provider()
    };
    for (state, email, verified) in [("s1", None, false), ("s2", Some("a@corp.example"), false)] {
        let (resolution, _) = sign_in(&p, &domains, state, &profile("1001", email, verified)).await;
        assert!(
            matches!(
                resolution,
                ExternalSignIn::Rejected(ExternalRejection::DomainNotAllowed)
            ),
            "{state}: {resolution:?}"
        );
    }
    let (resolution, _) = sign_in(
        &p,
        &domains,
        "s3",
        &profile("1001", Some("a@corp.example"), true),
    )
    .await;
    assert!(matches!(
        resolution,
        ExternalSignIn::VerificationRequired { .. }
    ));
}

/// A verification link never outlives the pending flow it completes.
#[tokio::test]
async fn verification_links_are_capped_by_the_pending_flow() {
    let p = product().await;
    let (token, browser) = verification_flow(&p, "s1", "1001").await;
    p.clock.advance(29 * 60);
    assert_eq!(
        p.external
            .request_email_verification(&provider(), &token, &browser, &addr("new@example.com"))
            .await
            .unwrap(),
        Ok(())
    );
    let secret = p.last_secret("external_email_verification").await;
    p.clock.advance(60);
    assert!(matches!(
        p.external
            .confirm_email_verification(&provider(), &secret, &browser)
            .await
            .unwrap(),
        ExternalSignIn::Rejected(ExternalRejection::FlowInvalid)
    ));
    let expires_at: chrono::DateTime<chrono::Utc> = {
        use sea_orm::ConnectionTrait;
        p.db.query_one_raw(sea_orm::Statement::from_string(
            sea_orm::DbBackend::Sqlite,
            "SELECT expires_at FROM aster_forge_verification_tokens",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index(0)
        .unwrap()
    };
    assert_eq!(
        expires_at,
        support::t0() + chrono::Duration::minutes(30),
        "the link expires with its flow, not 30 minutes after it was sent"
    );
}

// ---- usernames ---------------------------------------------------------------

#[tokio::test]
async fn provisioned_accounts_get_a_username_derived_under_the_policy() {
    let p = product().await;
    let provisioning = ExternalProviderPolicy {
        provisioning: AccountProvisioning::Automatic,
        ..provider()
    };
    for (state, subject, preferred, email, expected) in [
        (
            "s1",
            "2001",
            Some("Alice.Smith"),
            "a1@example.com",
            Some("alice-smith"),
        ),
        (
            "s2",
            "2002",
            Some("x"),
            "Jo.Doe@example.com",
            Some("jo-doe"),
        ),
        ("s3", "2003", None, "ab@example.com", None),
        (
            "s4",
            "2004",
            Some("averyveryverylongname"),
            "a4@example.com",
            Some("averyveryverylon"),
        ),
    ] {
        let profile = ExternalAuthProfile {
            preferred_username: preferred.map(str::to_string),
            ..profile(subject, Some(email), true)
        };
        let (resolution, _) = sign_in(&p, &provisioning, state, &profile).await;
        let ExternalSignIn::Provisioned { account, .. } = resolution else {
            panic!("{resolution:?}");
        };
        assert_eq!(p.username(account).await.as_deref(), expected, "{state}");
    }
}

#[tokio::test]
async fn password_links_accept_any_case_of_the_username() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    p.set_username(1, "alice").await;
    p.set_password(1, "right horse").await;
    let (token, browser) = verification_flow(&p, "s1", "1001").await;
    let outcome = p
        .external
        .link_with_password(
            &provider(),
            &token,
            &browser,
            CredentialAttempt {
                identifier: " ALICE ",
                password: "right horse",
                source: "198.51.100.7".parse().unwrap(),
            },
        )
        .await
        .unwrap();
    assert!(
        matches!(outcome, PasswordLink::LinkPending { account: 1, .. }),
        "{outcome:?}"
    );
}

// ---- review round: provisioning, providers, occupied addresses ------------

/// Mails a verification link for `email` on a fresh pending flow and
/// confirms it under `policy`.
async fn confirm_by_mail(
    p: &Product,
    policy: &ExternalProviderPolicy,
    state: &str,
    subject: &str,
    email: &str,
) -> ExternalSignIn<i64> {
    let (token, browser) = verification_flow(p, state, subject).await;
    p.external
        .request_email_verification(policy, &token, &browser, &addr(email))
        .await
        .unwrap()
        .unwrap();
    let secret = p.last_secret("external_email_verification").await;
    p.external
        .confirm_email_verification(policy, &secret, &browser)
        .await
        .unwrap()
}

#[tokio::test]
async fn every_provisioning_state_is_applied_at_the_callback_and_after_mail() {
    for (index, (state, at_callback, after_mail)) in [
        (AccountProvisioning::Never, false, false),
        (AccountProvisioning::AfterMailVerification, false, true),
        (AccountProvisioning::Automatic, true, true),
    ]
    .into_iter()
    .enumerate()
    {
        let p = product().await;
        let policy = ExternalProviderPolicy {
            provisioning: state,
            ..provider()
        };
        let (resolution, _) = sign_in(
            &p,
            &policy,
            "s1",
            &profile("2001", Some(&format!("callback{index}@example.com")), true),
        )
        .await;
        assert_eq!(
            matches!(resolution, ExternalSignIn::Provisioned { .. }),
            at_callback,
            "{state:?} at the callback: {resolution:?}"
        );
        if !at_callback {
            assert!(
                matches!(resolution, ExternalSignIn::VerificationRequired { .. }),
                "{state:?}: {resolution:?}"
            );
        }
        let before = p.account_count().await;
        // The flow starts under the default policy; the current policy at
        // the confirmation decides.
        let resolution = confirm_by_mail(
            &p,
            &policy,
            "s2",
            "2002",
            &format!("mail{index}@example.com"),
        )
        .await;
        if after_mail {
            assert!(
                matches!(resolution, ExternalSignIn::Provisioned { .. }),
                "{state:?} after mail: {resolution:?}"
            );
        } else {
            assert!(
                matches!(
                    resolution,
                    ExternalSignIn::Rejected(ExternalRejection::ProvisioningDisabled)
                ),
                "{state:?} after mail: {resolution:?}"
            );
            assert_eq!(p.account_count().await, before, "nothing created");
        }
    }
}

#[tokio::test]
async fn a_linked_identity_signs_in_only_through_its_own_provider() {
    let p = product().await;
    let github = ExternalProviderPolicy {
        provisioning: AccountProvisioning::Automatic,
        ..provider()
    };
    let (resolution, _) = sign_in(
        &p,
        &github,
        "s1",
        &profile("1001", Some("a@example.com"), true),
    )
    .await;
    assert!(
        matches!(resolution, ExternalSignIn::Provisioned { .. }),
        "{resolution:?}"
    );
    // Another provider with the same issuer namespace.
    let other = ExternalProviderPolicy {
        key: "github-enterprise".into(),
        ..github.clone()
    };
    let (resolution, _) = sign_in(
        &p,
        &other,
        "s2",
        &profile("1001", Some("a@example.com"), true),
    )
    .await;
    assert!(
        matches!(
            resolution,
            ExternalSignIn::Rejected(ExternalRejection::IdentityProviderMismatch)
        ),
        "{resolution:?}"
    );
    let (resolution, _) = sign_in(
        &p,
        &github,
        "s3",
        &profile("1001", Some("a@example.com"), true),
    )
    .await;
    assert!(
        matches!(resolution, ExternalSignIn::SignedIn { .. }),
        "{resolution:?}"
    );
}

/// An address an unconfirmed account holds never reaches the product's
/// unique constraint: the kernel finds the occupant and answers with an
/// outcome.
#[tokio::test]
async fn an_address_held_by_an_unconfirmed_account_is_not_provisioned() {
    let p = product().await;
    p.add_account(1, "pending@example.com", false, true).await;
    let automatic = ExternalProviderPolicy {
        provisioning: AccountProvisioning::Automatic,
        ..provider()
    };
    let (resolution, _) = sign_in(
        &p,
        &automatic,
        "s1",
        &profile("3001", Some("pending@example.com"), true),
    )
    .await;
    assert!(
        matches!(resolution, ExternalSignIn::VerificationRequired { .. }),
        "{resolution:?}"
    );
    let resolution = confirm_by_mail(&p, &automatic, "s2", "3002", "pending@example.com").await;
    assert!(
        matches!(
            resolution,
            ExternalSignIn::Rejected(ExternalRejection::AddressPendingConfirmation)
        ),
        "{resolution:?}"
    );
    assert_eq!(p.account_count().await, 1);
}

#[test]
fn allowed_domains_are_domains_in_one_form() {
    assert!(AllowedDomains::only(["@corp.example"]).is_err());
    let unicode = AllowedDomains::only(["b\u{fc}cher.example"]).unwrap();
    let punycode = AllowedDomains::only(["XN--BCHER-KVA.example"]).unwrap();
    assert_eq!(unicode, punycode);
    assert!(unicode.allows(&addr("a@b\u{fc}cher.example")));
    assert!(unicode.allows(&addr("a@xn--bcher-kva.example")));
    assert!(!unicode.allows(&addr("a@other.example")));
    assert!(AllowedDomains::any().allows(&addr("a@other.example")));
}

/// A refused completion rolls back only its own savepoint: the product's
/// transaction keeps its work and can commit, and the link stays
/// completable by the right account.
#[tokio::test]
async fn a_refused_completion_leaves_the_product_transaction_usable() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    p.add_account(2, "bob@example.com", true, true).await;
    let auto = ExternalProviderPolicy {
        verified_email_linking: VerifiedEmailLinking::OfferLink,
        ..provider()
    };
    let (resolution, browser) = sign_in(
        &p,
        &auto,
        "s1",
        &profile("1001", Some("alice@example.com"), true),
    )
    .await;
    let ExternalSignIn::LinkPending { pending, .. } = resolution else {
        panic!("{resolution:?}");
    };
    let committed: Result<(), DbError> = with_transaction(&p.db, async |txn| {
        use sea_orm::ConnectionTrait as _;
        txn.execute_unprepared("UPDATE accounts SET sessions_revoked = 7 WHERE id = 2")
            .await
            .map_err(DbError::from)?;
        let refused = p
            .external
            .complete_pending_link(txn, &auto, &pending, &browser, &2)
            .await
            .unwrap();
        assert_eq!(refused, Err(ExternalRejection::LinkAccountMismatch));
        Ok(())
    })
    .await;
    committed.unwrap();
    assert_eq!(
        p.account(2).await.unwrap().3,
        7,
        "the product's write committed"
    );
    assert_eq!(complete(&p, &auto, &pending, &browser, 1).await, Ok(true));
}

/// A password-based link rests on no address: a domain list checks the
/// provider's evidence, not the account's unrelated local address.
#[tokio::test]
async fn a_password_link_is_not_held_to_the_local_address_domain() {
    let p = product().await;
    p.add_account(1, "alice@personal.example", true, true).await;
    p.set_password(1, "right horse").await;
    let corp = ExternalProviderPolicy {
        allowed_domains: AllowedDomains::only(["corp.example"]).unwrap(),
        ..provider()
    };
    let (resolution, browser) = sign_in(
        &p,
        &corp,
        "s1",
        &profile("1001", Some("alice@corp.example"), true),
    )
    .await;
    let ExternalSignIn::VerificationRequired { flow_token, .. } = resolution else {
        panic!("{resolution:?}");
    };
    let outcome = p
        .external
        .link_with_password(
            &corp,
            flow_token.expose(),
            &browser,
            CredentialAttempt {
                identifier: "alice@personal.example",
                password: "right horse",
                source: "198.51.100.7".parse().unwrap(),
            },
        )
        .await
        .unwrap();
    let PasswordLink::LinkPending { pending, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(complete(&p, &corp, &pending, &browser, 1).await, Ok(true));
}

/// A verification request for a flow completed meanwhile sends nothing and
/// starts no cooldown: another flow can verify the address right away.
#[tokio::test]
async fn a_verification_request_for_a_completed_flow_sends_nothing() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    p.set_password(1, "right horse").await;
    let (token, browser) = verification_flow(&p, "s1", "1001").await;
    let outcome = p
        .external
        .link_with_password(
            &provider(),
            &token,
            &browser,
            CredentialAttempt {
                identifier: "alice@example.com",
                password: "right horse",
                source: "198.51.100.7".parse().unwrap(),
            },
        )
        .await
        .unwrap();
    let PasswordLink::LinkPending { pending, .. } = outcome else {
        panic!("{outcome:?}");
    };
    // The request has looked its flow up when the password link completes it.
    let scenario = Scenario::new();
    let before = scenario
        .arm("external_auth.email_verification.before_send")
        .unwrap();
    let request = scenario.spawn("request", {
        let external = p.external.clone();
        let (token, browser) = (token.clone(), browser.clone());
        async move {
            external
                .request_email_verification(&provider(), &token, &browser, &addr("new@example.com"))
                .await
                .unwrap()
        }
    });
    let paused = before.reached().await.unwrap();
    assert_eq!(
        complete(&p, &provider(), &pending, &browser, 1).await,
        Ok(true)
    );
    paused.release();
    assert_eq!(
        request.join().await.unwrap(),
        Err(ExternalRejection::FlowInvalid)
    );
    let (token, browser) = verification_flow(&p, "s2", "1002").await;
    p.external
        .request_email_verification(&provider(), &token, &browser, &addr("new@example.com"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        p.mails()
            .await
            .iter()
            .filter(|mail| mail.kind == "external_email_verification")
            .count(),
        1,
        "the refused request took no cooldown"
    );
}

/// Two confirmations of one mail link, and two completions of one pending
/// link, run together: exactly one of each succeeds.
#[tokio::test]
async fn concurrent_consumptions_of_one_flow_have_one_winner() {
    let p = product().await;
    let policy = provider();
    p.add_account(1, "alice@example.com", true, true).await;
    let (token, browser) = verification_flow(&p, "s1", "1001").await;
    p.external
        .request_email_verification(&provider(), &token, &browser, &addr("alice@example.com"))
        .await
        .unwrap()
        .unwrap();
    let secret = p.last_secret("external_email_verification").await;
    let (first, second) = tokio::join!(
        p.external
            .confirm_email_verification(&policy, &secret, &browser),
        p.external
            .confirm_email_verification(&policy, &secret, &browser),
    );
    let outcomes = [first.unwrap(), second.unwrap()];
    let pending: Vec<_> = outcomes
        .iter()
        .filter_map(|outcome| match outcome {
            ExternalSignIn::LinkPending { pending, .. } => Some(pending.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(pending.len(), 1, "{outcomes:?}");
    assert!(
        outcomes.iter().any(|outcome| matches!(
            outcome,
            ExternalSignIn::Rejected(ExternalRejection::FlowInvalid)
        )),
        "{outcomes:?}"
    );

    let (first, second) = tokio::join!(
        complete(&p, &policy, &pending[0], &browser, 1),
        complete(&p, &policy, &pending[0], &browser, 1),
    );
    let mut results = [first, second];
    results.sort_by_key(Result::is_err);
    assert_eq!(results, [Ok(true), Err(ExternalRejection::FlowInvalid)]);
}

/// A pending flow that expires while the product provisions the account is
/// refused at the consumption, and the provisioning is rolled back with it.
#[tokio::test]
async fn a_flow_expiring_during_provisioning_rolls_the_account_back() {
    let p = product().await;
    let (token, browser) = verification_flow(&p, "s1", "1001").await;
    p.clock.advance(29 * 60);
    p.external
        .request_email_verification(&provider(), &token, &browser, &addr("new@example.com"))
        .await
        .unwrap()
        .unwrap();
    let secret = p.last_secret("external_email_verification").await;
    p.clock.advance(59);
    let accounts = p.account_count().await;
    p.external
        .ports()
        .provision_seconds
        .store(2, Ordering::SeqCst);
    assert!(matches!(
        p.external
            .confirm_email_verification(&provider(), &secret, &browser)
            .await
            .unwrap(),
        ExternalSignIn::Rejected(ExternalRejection::FlowInvalid)
    ));
    assert_eq!(p.account_count().await, accounts, "rolled back");
}
