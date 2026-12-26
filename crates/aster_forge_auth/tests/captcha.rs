//! The captcha kernel over the memory cache and a manual clock: policy projection, the image
//! challenge's answer check, attempt budget and expiry, the token provider path, preview, and
//! the concurrency guarantees.

mod captcha_support;

use std::sync::Arc;

use aster_forge_auth::captcha::{
    CaptchaChallenge, CaptchaError, CaptchaPreview, CaptchaProof, CaptchaRequirement,
};
use aster_forge_cache::CacheExt;
use aster_forge_captcha::CaptchaPresentation;
use captcha_support::*;

fn proof<'a>(id: &'a str, answer: &'a str) -> Option<CaptchaProof<'a>> {
    CaptchaProof::challenge(Some(id), Some(answer))
}

async fn issue(kernel: &aster_forge_auth::captcha::Captcha) -> String {
    match kernel.challenge().await.expect("challenge") {
        CaptchaChallenge::Image {
            challenge_id,
            image_data_uri,
            mime,
            expires_in,
        } => {
            assert_eq!(mime, "image/jpeg");
            assert_eq!(expires_in, 120);
            assert!(image_data_uri.starts_with("data:image/jpeg;base64,"));
            challenge_id
        }
        CaptchaChallenge::Widget { .. } => panic!("image provider issued a widget"),
    }
}

#[tokio::test]
async fn a_disabled_or_untoggled_flow_passes_without_touching_the_cache() {
    let clock = test_clock();
    let cache = CountingCache::new(memory_cache());
    let mut policy = test_policy();
    policy.enabled = false;
    let kernel = make_kernel(cache.clone(), &clock, fixed_provider(), policy).await;
    kernel
        .verify_if_required(CaptchaRequirement::Login, None)
        .await
        .expect("disabled passes");
    assert_eq!((cache.reads(), cache.writes()), (0, 0));

    let mut policy = test_policy();
    policy.login_required = false;
    let kernel = make_kernel(cache.clone(), &clock, fixed_provider(), policy).await;
    kernel
        .verify_if_required(CaptchaRequirement::Login, None)
        .await
        .expect("untoggled flow passes");
    assert_eq!((cache.reads(), cache.writes()), (0, 0));
    assert!(matches!(
        kernel
            .verify_if_required(CaptchaRequirement::Register, None)
            .await,
        Err(CaptchaError::Required)
    ));
}

#[tokio::test]
async fn a_required_flow_refuses_a_missing_or_blank_proof() {
    let clock = test_clock();
    let kernel = make_kernel(memory_cache(), &clock, fixed_provider(), test_policy()).await;
    assert!(matches!(
        kernel
            .verify_if_required(CaptchaRequirement::Login, None)
            .await,
        Err(CaptchaError::Required)
    ));
    assert!(CaptchaProof::challenge(Some("  "), Some("x")).is_none());
    assert!(CaptchaProof::challenge(Some("id"), None).is_none());
    assert!(CaptchaProof::token(Some("  "), None).is_none());
}

#[tokio::test]
async fn the_public_policy_projects_the_effective_toggles_and_presentation() {
    let clock = test_clock();
    let mut policy = test_policy();
    policy.login_required = false;
    let kernel = make_kernel(memory_cache(), &clock, fixed_provider(), policy).await;
    let public = kernel.public_policy();
    assert!(public.enabled);
    assert!(!public.login_required);
    assert!(public.register_required);
    assert!(public.invitation_accept_required);
    assert!(public.register_activation_resend_required);
    assert_eq!(public.presentation, CaptchaPresentation::Image);

    let verifier = ScriptedVerifier::new();
    let token_kernel = make_kernel(
        memory_cache(),
        &clock,
        token_provider(Arc::clone(&verifier)),
        policy,
    )
    .await;
    assert_eq!(
        token_kernel.public_policy().presentation,
        CaptchaPresentation::Widget {
            kind: aster_forge_captcha::CaptchaKind::Turnstile,
            site_key: "site-key".to_owned(),
        }
    );
}

#[tokio::test]
async fn a_correct_answer_is_accepted_once_and_a_second_use_is_expired() {
    let clock = test_clock();
    let kernel = make_kernel(memory_cache(), &clock, fixed_provider(), test_policy()).await;
    let id = issue(&kernel).await;
    kernel
        .verify_if_required(CaptchaRequirement::Login, proof(&id, " a2b 3c "))
        .await
        .expect("normalized answer matches");
    assert!(matches!(
        kernel
            .verify_if_required(CaptchaRequirement::Login, proof(&id, ANSWER))
            .await,
        Err(CaptchaError::Expired)
    ));
}

#[tokio::test]
async fn a_wrong_answer_earns_exactly_max_attempts_invalids_then_expires() {
    let clock = test_clock();
    let kernel = make_kernel(memory_cache(), &clock, fixed_provider(), test_policy()).await;
    let id = issue(&kernel).await;
    for _ in 0..3 {
        assert!(matches!(
            kernel
                .verify_if_required(CaptchaRequirement::Login, proof(&id, "wrong"))
                .await,
            Err(CaptchaError::Invalid)
        ));
    }
    assert!(matches!(
        kernel
            .verify_if_required(CaptchaRequirement::Login, proof(&id, ANSWER))
            .await,
        Err(CaptchaError::Expired)
    ));
}

#[tokio::test]
async fn an_expired_challenge_is_refused_and_deleted() {
    let clock = test_clock();
    let kernel = make_kernel(memory_cache(), &clock, fixed_provider(), test_policy()).await;
    let id = issue(&kernel).await;
    advance(&clock, 120);
    assert!(matches!(
        kernel
            .verify_if_required(CaptchaRequirement::Login, proof(&id, ANSWER))
            .await,
        Err(CaptchaError::Expired)
    ));
}

#[tokio::test]
async fn an_unknown_challenge_is_expired() {
    let clock = test_clock();
    let kernel = make_kernel(memory_cache(), &clock, fixed_provider(), test_policy()).await;
    assert!(matches!(
        kernel
            .verify_if_required(CaptchaRequirement::Login, proof("nope", ANSWER))
            .await,
        Err(CaptchaError::Expired)
    ));
}

#[tokio::test]
async fn the_cache_holds_only_the_answer_hash() {
    let clock = test_clock();
    let cache = memory_cache();
    let kernel = make_kernel(Arc::clone(&cache), &clock, fixed_provider(), test_policy()).await;
    let id = issue(&kernel).await;
    let key = format!("{NAMESPACE}:challenge:{id}");
    let raw = cache.get_bytes(&key).await.expect("cached record");
    let text = String::from_utf8(raw).expect("utf8");
    assert!(!text.contains(ANSWER), "{text}");
    let value: serde_json::Value = serde_json::from_str(&text).expect("json");
    let value = value.as_object().expect("object");
    assert!(
        value
            .get("answer_hash")
            .is_some_and(serde_json::Value::is_string)
    );
    assert_eq!(
        value.get("budget_period_secs"),
        Some(&serde_json::json!(120))
    );
    assert!(value.get("answer").is_none());
}

#[tokio::test]
async fn a_ttl_change_does_not_rearm_an_in_flight_budget() {
    let clock = test_clock();
    let kernel = make_kernel(memory_cache(), &clock, fixed_provider(), test_policy()).await;
    let id = issue(&kernel).await;
    for _ in 0..3 {
        assert!(matches!(
            kernel
                .verify_if_required(CaptchaRequirement::Login, proof(&id, "wrong"))
                .await,
            Err(CaptchaError::Invalid)
        ));
    }
    let mut shorter = test_policy();
    shorter.ttl = aster_forge_auth::captcha::CaptchaTtl::secs::<10>();
    kernel.set_policy(shorter);
    assert!(matches!(
        kernel
            .verify_if_required(CaptchaRequirement::Login, proof(&id, ANSWER))
            .await,
        Err(CaptchaError::Expired)
    ));
}

#[tokio::test]
async fn tightening_max_attempts_applies_to_an_in_flight_challenge() {
    let clock = test_clock();
    let kernel = make_kernel(memory_cache(), &clock, fixed_provider(), test_policy()).await;
    let id = issue(&kernel).await;
    let mut tighter = test_policy();
    tighter.max_attempts = aster_forge_auth::captcha::CaptchaMaxAttempts::new::<1>();
    kernel.set_policy(tighter);
    assert!(matches!(
        kernel
            .verify_if_required(CaptchaRequirement::Login, proof(&id, "wrong"))
            .await,
        Err(CaptchaError::Invalid)
    ));
    assert!(matches!(
        kernel
            .verify_if_required(CaptchaRequirement::Login, proof(&id, ANSWER))
            .await,
        Err(CaptchaError::Expired)
    ));
}

#[tokio::test]
async fn a_spent_budget_with_the_record_cached_answers_expired() {
    let clock = test_clock();
    let cache = memory_cache();
    let kernel = make_kernel(Arc::clone(&cache), &clock, fixed_provider(), test_policy()).await;
    let id = issue(&kernel).await;
    let limiter = test_limiter(Arc::clone(&cache), &clock).await;
    let limit = aster_forge_cache::GcraLimit::new(
        std::time::Duration::from_mins(2),
        std::num::NonZeroU32::new(3).expect("nonzero"),
    )
    .expect("limit");
    let bucket = format!("{NAMESPACE}:attempts:{id}");
    for _ in 0..3 {
        let outcome = limiter
            .acquire(&bucket, limit, aster_forge_cache::GcraFallback::Local)
            .await
            .expect("decides");
        assert!(outcome.is_allowed());
    }
    assert!(matches!(
        kernel
            .verify_if_required(CaptchaRequirement::Login, proof(&id, "wrong"))
            .await,
        Err(CaptchaError::Expired)
    ));
    // The record stays for a racing request that did get a slot; every later attempt reads the
    // spent bucket and answers expired.
    assert!(
        cache
            .get_bytes(&format!("{NAMESPACE}:challenge:{id}"))
            .await
            .is_some()
    );
    assert!(matches!(
        kernel
            .verify_if_required(CaptchaRequirement::Login, proof(&id, ANSWER))
            .await,
        Err(CaptchaError::Expired)
    ));
}

/// A request whose budget is spent must not delete the record a racing request with the last
/// slot is about to consume: the winner's `take` must still find it and be accepted.
#[tokio::test]
async fn a_spent_request_does_not_delete_the_record_a_winner_consumes() {
    let clock = test_clock();
    let cache = memory_cache();
    let kernel = make_kernel(Arc::clone(&cache), &clock, fixed_provider(), test_policy()).await;
    let id = issue(&kernel).await;
    // Spend the budget directly to the state a racing request would see after another request
    // took the last slot: `Last` was granted, and this request gets `Spent`.
    let limiter = test_limiter(Arc::clone(&cache), &clock).await;
    let limit = aster_forge_cache::GcraLimit::new(
        std::time::Duration::from_mins(2),
        std::num::NonZeroU32::new(3).expect("nonzero"),
    )
    .expect("limit");
    let bucket = format!("{NAMESPACE}:attempts:{id}");
    for _ in 0..3 {
        let outcome = limiter
            .acquire(&bucket, limit, aster_forge_cache::GcraFallback::Local)
            .await
            .expect("decides");
        assert!(outcome.is_allowed());
    }
    // The spent request (wrong answer) answers expired and leaves the record.
    assert!(matches!(
        kernel
            .verify_if_required(CaptchaRequirement::Login, proof(&id, "wrong"))
            .await,
        Err(CaptchaError::Expired)
    ));
    // Simulate the winner: the record is still there, so a direct take (what the winner's
    // correct path does after its `Last` grant) finds it.
    let taken: Option<serde_json::Value> = cache.take(&format!("{NAMESPACE}:challenge:{id}")).await;
    assert!(
        taken.is_some(),
        "the spent request must not have deleted the record"
    );
}

#[tokio::test]
async fn racing_wrong_answers_admit_exactly_the_budget() {
    let clock = test_clock();
    let kernel =
        Arc::new(make_kernel(memory_cache(), &clock, fixed_provider(), test_policy()).await);
    let id = issue(&kernel).await;
    let mut handles = Vec::new();
    for _ in 0..8 {
        let kernel = Arc::clone(&kernel);
        let id = id.clone();
        handles.push(tokio::spawn(async move {
            kernel
                .verify_if_required(CaptchaRequirement::Login, proof(&id, "wrong"))
                .await
        }));
    }
    let mut invalid = 0;
    let mut expired = 0;
    for handle in handles {
        match handle.await.expect("joined") {
            Err(CaptchaError::Invalid) => invalid += 1,
            Err(CaptchaError::Expired) => expired += 1,
            other => panic!("unexpected outcome: {other:?}"),
        }
    }
    assert_eq!(invalid, 3);
    assert_eq!(expired, 5);
}

/// A correct answer spends an attempt too: with the budget already drained by other guesses,
/// the right answer is expired instead of accepted (the budget caps every guess, not only
/// wrong ones).
#[tokio::test]
async fn a_correct_answer_needs_a_budget_slot() {
    let clock = test_clock();
    let cache = memory_cache();
    let kernel = make_kernel(Arc::clone(&cache), &clock, fixed_provider(), test_policy()).await;
    let id = issue(&kernel).await;
    let limiter = test_limiter(Arc::clone(&cache), &clock).await;
    let limit = aster_forge_cache::GcraLimit::new(
        std::time::Duration::from_mins(2),
        std::num::NonZeroU32::new(3).expect("nonzero"),
    )
    .expect("limit");
    let bucket = format!("{NAMESPACE}:attempts:{id}");
    for _ in 0..3 {
        let outcome = limiter
            .acquire(&bucket, limit, aster_forge_cache::GcraFallback::Local)
            .await
            .expect("decides");
        assert!(outcome.is_allowed());
    }
    assert!(matches!(
        kernel
            .verify_if_required(CaptchaRequirement::Login, proof(&id, ANSWER))
            .await,
        Err(CaptchaError::Expired)
    ));
}

/// The same holds when the last slot is spent by a wrong answer: the right answer on a budget
/// that is gone answers expired without being compared as accepted.
#[tokio::test]
async fn a_correct_answer_after_the_budget_is_spent_is_expired() {
    let clock = test_clock();
    let kernel = make_kernel(memory_cache(), &clock, fixed_provider(), test_policy()).await;
    let id = issue(&kernel).await;
    // One wrong answer with max_attempts = 1 spends the last slot and deletes the record.
    let mut single = test_policy();
    single.max_attempts = aster_forge_auth::captcha::CaptchaMaxAttempts::new::<1>();
    kernel.set_policy(single);
    assert!(matches!(
        kernel
            .verify_if_required(CaptchaRequirement::Login, proof(&id, "wrong"))
            .await,
        Err(CaptchaError::Invalid)
    ));
    assert!(matches!(
        kernel
            .verify_if_required(CaptchaRequirement::Login, proof(&id, ANSWER))
            .await,
        Err(CaptchaError::Expired)
    ));
}

/// The deadline is checked again after the atomic take: a take that completes past
/// `expires_at` answers expired, even though the record was still cached.
#[tokio::test]
async fn a_take_that_completes_past_the_deadline_is_expired() {
    let clock = test_clock();
    let cache = CountingCache::watching_clock(memory_cache(), &clock, 120);
    let kernel = make_kernel(cache.clone(), &clock, fixed_provider(), test_policy()).await;
    let id = issue(&kernel).await;
    assert!(matches!(
        kernel
            .verify_if_required(CaptchaRequirement::Login, proof(&id, ANSWER))
            .await,
        Err(CaptchaError::Expired)
    ));
}

#[tokio::test]
async fn racing_correct_answers_accept_exactly_one() {
    let clock = test_clock();
    let cache = CountingCache::with_read_barrier(memory_cache(), 2);
    let kernel =
        Arc::new(make_kernel(cache.clone(), &clock, fixed_provider(), test_policy()).await);
    let id = issue(&kernel).await;
    let mut handles = Vec::new();
    for _ in 0..2 {
        let kernel = Arc::clone(&kernel);
        let id = id.clone();
        handles.push(tokio::spawn(async move {
            kernel
                .verify_if_required(CaptchaRequirement::Login, proof(&id, ANSWER))
                .await
        }));
    }
    let mut accepted = 0;
    let mut expired = 0;
    for handle in handles {
        match handle.await.expect("joined") {
            Ok(()) => accepted += 1,
            Err(CaptchaError::Expired) => expired += 1,
            other => panic!("unexpected outcome: {other:?}"),
        }
    }
    assert_eq!(accepted, 1, "only one racing correct answer is accepted");
    assert_eq!(expired, 1);
}

#[tokio::test]
async fn preview_renders_without_storing() {
    let clock = test_clock();
    let cache = CountingCache::new(memory_cache());
    let kernel = make_kernel(cache.clone(), &clock, fixed_provider(), test_policy()).await;
    let mut pending = test_policy();
    pending.image.preset = aster_forge_captcha::CaptchaRenderPreset::Hardened;
    match kernel.preview(&pending).await.expect("preview") {
        CaptchaPreview::Image {
            image_data_uri,
            mime,
        } => {
            assert_eq!(mime, "image/jpeg");
            assert!(image_data_uri.starts_with("data:image/jpeg;base64,"));
        }
        CaptchaPreview::Widget { .. } => panic!("image provider previewed a widget"),
    }
    assert_eq!((cache.reads(), cache.writes()), (0, 0));
}

#[tokio::test]
async fn the_token_path_verifies_without_touching_the_cache() {
    let clock = test_clock();
    let cache = CountingCache::new(memory_cache());
    let verifier = ScriptedVerifier::new();
    let kernel = make_kernel(
        cache.clone(),
        &clock,
        token_provider(Arc::clone(&verifier)),
        test_policy(),
    )
    .await;
    match kernel.challenge().await.expect("challenge") {
        CaptchaChallenge::Widget { presentation } => {
            assert_eq!(
                presentation,
                CaptchaPresentation::Widget {
                    kind: aster_forge_captcha::CaptchaKind::Turnstile,
                    site_key: "site-key".to_owned(),
                }
            );
        }
        CaptchaChallenge::Image { .. } => panic!("token provider issued an image"),
    }
    assert_eq!(cache.writes(), 0);
    kernel
        .verify_if_required(
            CaptchaRequirement::Login,
            CaptchaProof::token(Some("ok"), None),
        )
        .await
        .expect("accepted token");
    assert!(matches!(
        kernel
            .verify_if_required(
                CaptchaRequirement::Login,
                CaptchaProof::token(Some("no"), None)
            )
            .await,
        Err(CaptchaError::Invalid)
    ));
    assert!(matches!(
        kernel
            .verify_if_required(
                CaptchaRequirement::Login,
                CaptchaProof::token(Some("boom"), None)
            )
            .await,
        Err(CaptchaError::Unavailable(_))
    ));
    assert!(matches!(
        kernel
            .verify_if_required(CaptchaRequirement::Login, None)
            .await,
        Err(CaptchaError::Required)
    ));
    assert_eq!(verifier.calls(), 3);
    assert_eq!((cache.reads(), cache.writes()), (0, 0));
}

#[tokio::test]
async fn an_oversized_token_is_invalid_before_any_outbound_call() {
    let clock = test_clock();
    let verifier = ScriptedVerifier::new();
    let kernel = make_kernel(
        memory_cache(),
        &clock,
        token_provider(Arc::clone(&verifier)),
        test_policy(),
    )
    .await;
    let long = "x".repeat(aster_forge_auth::captcha::MAX_CAPTCHA_TOKEN_BYTES + 1);
    assert!(matches!(
        kernel
            .verify_if_required(
                CaptchaRequirement::Login,
                CaptchaProof::token(Some(&long), None)
            )
            .await,
        Err(CaptchaError::Invalid)
    ));
    assert_eq!(verifier.calls(), 0);
}

#[tokio::test]
async fn a_proof_of_the_other_shape_is_invalid() {
    let clock = test_clock();
    let image_kernel = make_kernel(memory_cache(), &clock, fixed_provider(), test_policy()).await;
    assert!(matches!(
        image_kernel
            .verify_if_required(
                CaptchaRequirement::Login,
                CaptchaProof::token(Some("ok"), None)
            )
            .await,
        Err(CaptchaError::Invalid)
    ));
    let verifier = ScriptedVerifier::new();
    let token_kernel = make_kernel(
        memory_cache(),
        &clock,
        token_provider(verifier),
        test_policy(),
    )
    .await;
    assert!(matches!(
        token_kernel
            .verify_if_required(CaptchaRequirement::Login, proof("id", "answer"))
            .await,
        Err(CaptchaError::Invalid)
    ));
}

#[tokio::test]
async fn the_policy_can_be_reloaded() {
    let clock = test_clock();
    let kernel = make_kernel(memory_cache(), &clock, fixed_provider(), test_policy()).await;
    assert!(kernel.policy().enabled);
    let mut off = test_policy();
    off.enabled = false;
    kernel.set_policy(off);
    assert!(!kernel.policy().enabled);
    kernel
        .verify_if_required(CaptchaRequirement::Login, None)
        .await
        .expect("disabled after reload");
}
