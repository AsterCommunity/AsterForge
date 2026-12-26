//! The captcha kernel's backend-independent scenarios: run on the memory cache and on a real
//! Redis, each scenario under its own namespace so a shared backend never sees another's state.
#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use std::sync::Arc;

use aster_forge_auth::captcha::{CaptchaChallenge, CaptchaError, CaptchaProof, CaptchaRequirement};
use aster_forge_cache::{CacheBackend, CacheExt};
use aster_forge_utils::reverse_dns::ReverseDns;

use super::{
    ANSWER, ScriptedVerifier, advance, fixed_provider, make_kernel_in, test_clock, test_limiter,
    test_policy, token_provider,
};

fn proof<'a>(id: &'a str, answer: &'a str) -> Option<CaptchaProof<'a>> {
    CaptchaProof::challenge(Some(id), Some(answer))
}

/// One scenario's namespace: `prefix` plus a short lowercase base-36 digest of `name`, so it
/// fits a reverse-DNS segment (at most 63 bytes), never collides with another scenario, and on
/// a shared Redis never sees another scenario's state.
fn child_namespace(prefix: &ReverseDns, name: &str) -> ReverseDns {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    name.hash(&mut hasher);
    let digest = hasher.finish();
    ReverseDns::parse(&format!("{prefix}.s{digest:x}")).expect("a namespace")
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

/// A kernel and a fresh namespace for one scenario.
async fn kernel(
    cache: Arc<dyn CacheBackend>,
    namespace: ReverseDns,
) -> (
    aster_forge_auth::captcha::Captcha,
    aster_forge_utils::time::ManualClock,
) {
    let clock = test_clock();
    let kernel = make_kernel_in(cache, &clock, fixed_provider(), test_policy(), namespace).await;
    (kernel, clock)
}

/// Runs every backend-independent scenario against `cache` (a fresh cache per scenario, under
/// `prefix`'s child namespaces).
pub async fn run_all<F, Fut>(prefix: &ReverseDns, cache: F)
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Arc<dyn CacheBackend>>,
{
    macro_rules! scenario {
        ($name:ident) => {
            let namespace = child_namespace(prefix, stringify!($name));
            $name(cache().await, namespace).await
        };
    }
    scenario!(a_correct_answer_is_accepted_once_and_a_second_use_is_expired);
    scenario!(a_wrong_answer_earns_exactly_max_attempts_invalids_then_expires);
    scenario!(an_expired_challenge_is_refused_and_deleted);
    scenario!(an_unknown_challenge_is_expired);
    scenario!(the_cache_holds_only_the_answer_hash);
    scenario!(a_ttl_change_does_not_rearm_an_in_flight_budget);
    scenario!(tightening_max_attempts_applies_to_an_in_flight_challenge);
    scenario!(a_spent_budget_with_the_record_cached_answers_expired);
    scenario!(a_spent_request_does_not_delete_the_record_a_winner_consumes);
    scenario!(a_correct_answer_needs_a_budget_slot);
    scenario!(a_correct_answer_after_the_budget_is_spent_is_expired);
    scenario!(racing_wrong_answers_admit_exactly_the_budget);
    scenario!(racing_correct_answers_accept_exactly_one);
    scenario!(the_token_path_verifies_without_touching_the_cache);
    scenario!(an_oversized_token_is_invalid_before_any_outbound_call);
    scenario!(a_proof_of_the_other_shape_is_invalid);
    scenario!(a_required_flow_refuses_a_missing_or_blank_proof);
    scenario!(blank_proof_fields_are_required_before_cache_or_verifier);
    scenario!(the_public_policy_projects_the_effective_toggles_and_presentation);
    scenario!(the_policy_can_be_reloaded);
    scenario!(a_correct_answer_on_the_only_slot_is_accepted);
    scenario!(an_answer_one_second_before_expiry_is_accepted);
    scenario!(an_answer_at_the_exact_expiry_is_expired);
    scenario!(a_token_at_the_length_bound_is_submitted);
}

pub async fn a_correct_answer_is_accepted_once_and_a_second_use_is_expired(
    cache: Arc<dyn CacheBackend>,
    namespace: ReverseDns,
) {
    let (kernel, _clock) = kernel(cache, namespace).await;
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

pub async fn a_wrong_answer_earns_exactly_max_attempts_invalids_then_expires(
    cache: Arc<dyn CacheBackend>,
    namespace: ReverseDns,
) {
    let (kernel, _clock) = kernel(cache, namespace).await;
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

pub async fn an_expired_challenge_is_refused_and_deleted(
    cache: Arc<dyn CacheBackend>,
    namespace: ReverseDns,
) {
    let (kernel, clock) = kernel(cache, namespace).await;
    let id = issue(&kernel).await;
    advance(&clock, 120);
    assert!(matches!(
        kernel
            .verify_if_required(CaptchaRequirement::Login, proof(&id, ANSWER))
            .await,
        Err(CaptchaError::Expired)
    ));
}

pub async fn an_unknown_challenge_is_expired(cache: Arc<dyn CacheBackend>, namespace: ReverseDns) {
    let (kernel, _clock) = kernel(cache, namespace).await;
    assert!(matches!(
        kernel
            .verify_if_required(CaptchaRequirement::Login, proof("nope", ANSWER))
            .await,
        Err(CaptchaError::Expired)
    ));
}

pub async fn the_cache_holds_only_the_answer_hash(
    cache: Arc<dyn CacheBackend>,
    namespace: ReverseDns,
) {
    let (kernel, _clock) = kernel(Arc::clone(&cache), namespace.clone()).await;
    let id = issue(&kernel).await;
    let key = format!("{namespace}:challenge:{id}");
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

pub async fn a_ttl_change_does_not_rearm_an_in_flight_budget(
    cache: Arc<dyn CacheBackend>,
    namespace: ReverseDns,
) {
    let (kernel, _clock) = kernel(cache, namespace).await;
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

pub async fn tightening_max_attempts_applies_to_an_in_flight_challenge(
    cache: Arc<dyn CacheBackend>,
    namespace: ReverseDns,
) {
    let (kernel, _clock) = kernel(cache, namespace).await;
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

async fn drain_budget(cache: &Arc<dyn CacheBackend>, namespace: &ReverseDns, id: &str) {
    let clock = test_clock();
    let limiter = test_limiter(Arc::clone(cache), &clock).await;
    let limit = aster_forge_cache::GcraLimit::new(
        std::time::Duration::from_mins(2),
        std::num::NonZeroU32::new(3).expect("nonzero"),
    )
    .expect("limit");
    let bucket = format!("{namespace}:attempts:{id}");
    for _ in 0..3 {
        let outcome = limiter
            .acquire(&bucket, limit, aster_forge_cache::GcraFallback::Local)
            .await
            .expect("decides");
        assert!(outcome.is_allowed());
    }
}

pub async fn a_spent_budget_with_the_record_cached_answers_expired(
    cache: Arc<dyn CacheBackend>,
    namespace: ReverseDns,
) {
    let (kernel, _clock) = kernel(Arc::clone(&cache), namespace.clone()).await;
    let id = issue(&kernel).await;
    drain_budget(&cache, &namespace, &id).await;
    assert!(matches!(
        kernel
            .verify_if_required(CaptchaRequirement::Login, proof(&id, "wrong"))
            .await,
        Err(CaptchaError::Expired)
    ));
    assert!(
        cache
            .get_bytes(&format!("{namespace}:challenge:{id}"))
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

pub async fn a_spent_request_does_not_delete_the_record_a_winner_consumes(
    cache: Arc<dyn CacheBackend>,
    namespace: ReverseDns,
) {
    let (kernel, _clock) = kernel(Arc::clone(&cache), namespace.clone()).await;
    let id = issue(&kernel).await;
    drain_budget(&cache, &namespace, &id).await;
    assert!(matches!(
        kernel
            .verify_if_required(CaptchaRequirement::Login, proof(&id, "wrong"))
            .await,
        Err(CaptchaError::Expired)
    ));
    let taken: Option<serde_json::Value> = cache.take(&format!("{namespace}:challenge:{id}")).await;
    assert!(
        taken.is_some(),
        "the spent request must not have deleted the record"
    );
}

pub async fn a_correct_answer_needs_a_budget_slot(
    cache: Arc<dyn CacheBackend>,
    namespace: ReverseDns,
) {
    let (kernel, _clock) = kernel(Arc::clone(&cache), namespace.clone()).await;
    let id = issue(&kernel).await;
    drain_budget(&cache, &namespace, &id).await;
    assert!(matches!(
        kernel
            .verify_if_required(CaptchaRequirement::Login, proof(&id, ANSWER))
            .await,
        Err(CaptchaError::Expired)
    ));
}

pub async fn a_correct_answer_after_the_budget_is_spent_is_expired(
    cache: Arc<dyn CacheBackend>,
    namespace: ReverseDns,
) {
    let (kernel, _clock) = kernel(cache, namespace).await;
    let id = issue(&kernel).await;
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

pub async fn racing_wrong_answers_admit_exactly_the_budget(
    cache: Arc<dyn CacheBackend>,
    namespace: ReverseDns,
) {
    let (kernel, _clock) = kernel(cache, namespace).await;
    let kernel = Arc::new(kernel);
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

pub async fn racing_correct_answers_accept_exactly_one(
    cache: Arc<dyn CacheBackend>,
    namespace: ReverseDns,
) {
    let (kernel, _clock) = kernel(cache, namespace).await;
    let kernel = Arc::new(kernel);
    let id = issue(&kernel).await;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut handles = Vec::new();
    for _ in 0..2 {
        let kernel = Arc::clone(&kernel);
        let id = id.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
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

pub async fn the_token_path_verifies_without_touching_the_cache(
    cache: Arc<dyn CacheBackend>,
    namespace: ReverseDns,
) {
    let clock = test_clock();
    let verifier = ScriptedVerifier::new();
    let kernel = make_kernel_in(
        cache,
        &clock,
        token_provider(Arc::clone(&verifier)),
        test_policy(),
        namespace,
    )
    .await;
    match kernel.challenge().await.expect("challenge") {
        CaptchaChallenge::Widget { presentation } => {
            assert_eq!(
                presentation,
                aster_forge_captcha::CaptchaPresentation::Widget {
                    kind: aster_forge_captcha::CaptchaKind::Turnstile,
                    site_key: "site-key".to_owned(),
                }
            );
        }
        CaptchaChallenge::Image { .. } => panic!("token provider issued an image"),
    }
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
    assert_eq!(verifier.calls(), 3);
}

pub async fn an_oversized_token_is_invalid_before_any_outbound_call(
    cache: Arc<dyn CacheBackend>,
    namespace: ReverseDns,
) {
    let clock = test_clock();
    let verifier = ScriptedVerifier::new();
    let kernel = make_kernel_in(
        cache,
        &clock,
        token_provider(Arc::clone(&verifier)),
        test_policy(),
        namespace,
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

pub async fn a_proof_of_the_other_shape_is_invalid(
    cache: Arc<dyn CacheBackend>,
    namespace: ReverseDns,
) {
    let clock = test_clock();
    let image_kernel = make_kernel_in(
        Arc::clone(&cache),
        &clock,
        fixed_provider(),
        test_policy(),
        namespace.clone(),
    )
    .await;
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
    let token_kernel = make_kernel_in(
        cache,
        &clock,
        token_provider(verifier),
        test_policy(),
        namespace,
    )
    .await;
    assert!(matches!(
        token_kernel
            .verify_if_required(CaptchaRequirement::Login, proof("id", "answer"))
            .await,
        Err(CaptchaError::Invalid)
    ));
}

pub async fn a_required_flow_refuses_a_missing_or_blank_proof(
    cache: Arc<dyn CacheBackend>,
    namespace: ReverseDns,
) {
    let (kernel, _clock) = kernel(cache, namespace).await;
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

/// A directly constructed proof with blank fields answers `Required` before touching the cache,
/// the attempt budget or a token verifier.
pub async fn blank_proof_fields_are_required_before_cache_or_verifier(
    cache: Arc<dyn CacheBackend>,
    namespace: ReverseDns,
) {
    let clock = test_clock();
    let kernel = make_kernel_in(
        Arc::clone(&cache),
        &clock,
        fixed_provider(),
        test_policy(),
        namespace.clone(),
    )
    .await;
    for (challenge_id, answer) in [("  ", "x"), ("id", "  "), ("", "")] {
        assert!(matches!(
            kernel
                .verify_if_required(
                    CaptchaRequirement::Login,
                    Some(CaptchaProof::Challenge {
                        challenge_id,
                        answer,
                    })
                )
                .await,
            Err(CaptchaError::Required)
        ));
    }
    let verifier = ScriptedVerifier::new();
    let token_kernel = make_kernel_in(
        cache,
        &clock,
        token_provider(Arc::clone(&verifier)),
        test_policy(),
        namespace,
    )
    .await;
    for token in ["", "   "] {
        assert!(matches!(
            token_kernel
                .verify_if_required(
                    CaptchaRequirement::Login,
                    Some(CaptchaProof::Token {
                        token,
                        source: None
                    })
                )
                .await,
            Err(CaptchaError::Required)
        ));
    }
    assert_eq!(
        verifier.calls(),
        0,
        "a blank token never reaches the verifier"
    );
}

pub async fn the_public_policy_projects_the_effective_toggles_and_presentation(
    cache: Arc<dyn CacheBackend>,
    namespace: ReverseDns,
) {
    let clock = test_clock();
    let mut policy = test_policy();
    policy.login_required = false;
    let kernel = make_kernel_in(
        Arc::clone(&cache),
        &clock,
        fixed_provider(),
        policy,
        namespace.clone(),
    )
    .await;
    let public = kernel.public_policy();
    assert!(public.enabled);
    assert!(!public.login_required);
    assert!(public.register_required);
    assert!(public.invitation_accept_required);
    assert!(public.register_activation_resend_required);
    assert_eq!(
        public.presentation,
        aster_forge_captcha::CaptchaPresentation::Image
    );

    let verifier = ScriptedVerifier::new();
    let token_kernel = make_kernel_in(
        cache,
        &clock,
        token_provider(Arc::clone(&verifier)),
        policy,
        namespace,
    )
    .await;
    assert_eq!(
        token_kernel.public_policy().presentation,
        aster_forge_captcha::CaptchaPresentation::Widget {
            kind: aster_forge_captcha::CaptchaKind::Turnstile,
            site_key: "site-key".to_owned(),
        }
    );
}

pub async fn the_policy_can_be_reloaded(cache: Arc<dyn CacheBackend>, namespace: ReverseDns) {
    let (kernel, _clock) = kernel(cache, namespace).await;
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

pub async fn a_correct_answer_on_the_only_slot_is_accepted(
    cache: Arc<dyn CacheBackend>,
    namespace: ReverseDns,
) {
    let (kernel, _clock) = kernel(cache, namespace).await;
    let id = issue(&kernel).await;
    let mut single = test_policy();
    single.max_attempts = aster_forge_auth::captcha::CaptchaMaxAttempts::new::<1>();
    kernel.set_policy(single);
    kernel
        .verify_if_required(CaptchaRequirement::Login, proof(&id, ANSWER))
        .await
        .expect("the only slot accepts the correct answer");
}

/// The deadline boundary: one second before `expires_at` the challenge is still open.
pub async fn an_answer_one_second_before_expiry_is_accepted(
    cache: Arc<dyn CacheBackend>,
    namespace: ReverseDns,
) {
    let clock = test_clock();
    let kernel = make_kernel_in(
        Arc::clone(&cache),
        &clock,
        fixed_provider(),
        test_policy(),
        namespace,
    )
    .await;
    let id = issue(&kernel).await;
    advance(&clock, 119);
    kernel
        .verify_if_required(CaptchaRequirement::Login, proof(&id, ANSWER))
        .await
        .expect("still inside the lifetime");
}

/// The deadline boundary: at `expires_at` (the exact second) the challenge is expired.
pub async fn an_answer_at_the_exact_expiry_is_expired(
    cache: Arc<dyn CacheBackend>,
    namespace: ReverseDns,
) {
    let clock = test_clock();
    let kernel = make_kernel_in(
        Arc::clone(&cache),
        &clock,
        fixed_provider(),
        test_policy(),
        namespace,
    )
    .await;
    let id = issue(&kernel).await;
    advance(&clock, 120);
    assert!(matches!(
        kernel
            .verify_if_required(CaptchaRequirement::Login, proof(&id, ANSWER))
            .await,
        Err(CaptchaError::Expired)
    ));
}

/// The token-length bound: a token of exactly `MAX_CAPTCHA_TOKEN_BYTES` is still submitted to
/// the verifier (and refused there), one byte above is refused without a verifier call.
pub async fn a_token_at_the_length_bound_is_submitted(
    cache: Arc<dyn CacheBackend>,
    namespace: ReverseDns,
) {
    let clock = test_clock();
    let verifier = ScriptedVerifier::new();
    let kernel = make_kernel_in(
        cache,
        &clock,
        token_provider(Arc::clone(&verifier)),
        test_policy(),
        namespace,
    )
    .await;
    let at_bound = "y".repeat(aster_forge_auth::captcha::MAX_CAPTCHA_TOKEN_BYTES);
    assert!(matches!(
        kernel
            .verify_if_required(
                CaptchaRequirement::Login,
                CaptchaProof::token(Some(&at_bound), None)
            )
            .await,
        Err(CaptchaError::Unavailable(_))
    ));
    assert_eq!(
        verifier.calls(),
        1,
        "a token at the bound reaches the verifier"
    );
    let above = "y".repeat(aster_forge_auth::captcha::MAX_CAPTCHA_TOKEN_BYTES + 1);
    assert!(matches!(
        kernel
            .verify_if_required(
                CaptchaRequirement::Login,
                CaptchaProof::token(Some(&above), None)
            )
            .await,
        Err(CaptchaError::Invalid)
    ));
    assert_eq!(
        verifier.calls(),
        1,
        "a token over the bound never reaches the verifier"
    );
}
