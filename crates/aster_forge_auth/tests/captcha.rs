//! The captcha kernel over the memory cache and a manual clock: the shared backend contract,
//! plus the memory-only wrappers (counting cache, barrier interleavings, clock-advancing cache).

mod captcha_support;
#[path = "captcha/memory_support.rs"]
mod memory_support;

use std::sync::Arc;

use aster_forge_auth::captcha::{
    CaptchaChallenge, CaptchaError, CaptchaPreview, CaptchaProof, CaptchaRequirement,
};
use aster_forge_utils::reverse_dns::ReverseDns;
use captcha_support::*;
use memory_support::*;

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

/// The backend contract on the memory cache: the same scenarios the Redis set runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn memory_cache_satisfies_the_captcha_contract() {
    let prefix = ReverseDns::parse(&format!(
        "com.astercosm.forge.captcha.memory.p{}",
        std::process::id()
    ))
    .expect("a namespace");
    captcha_support::contract::run_all(&prefix, || async { memory_cache() }).await;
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

/// A correct answer consumes the record atomically: with the read barrier, both requests hold
/// the same live record before one take wins and the other sees it gone.
#[tokio::test]
async fn racing_correct_answers_accept_exactly_one_with_a_read_barrier() {
    let clock = test_clock();
    let cache = CountingCache::with_read_barrier(memory_cache(), 2);
    let kernel = Arc::new(
        make_kernel_in(
            cache.clone(),
            &clock,
            fixed_provider(),
            test_policy(),
            ReverseDns::new(NAMESPACE),
        )
        .await,
    );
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
    kernel
        .verify_if_required(
            CaptchaRequirement::Login,
            CaptchaProof::token(Some("ok"), None),
        )
        .await
        .expect("accepted token");
    assert_eq!(verifier.calls(), 1);
    assert_eq!((cache.reads(), cache.writes()), (0, 0));
}

/// The token path never reads or writes the challenge cache; a token provider's preview is its
/// widget descriptor.
#[tokio::test]
async fn a_token_preview_is_the_widget_descriptor() {
    let clock = test_clock();
    let verifier = ScriptedVerifier::new();
    let kernel = make_kernel(
        memory_cache(),
        &clock,
        token_provider(verifier),
        test_policy(),
    )
    .await;
    match kernel.preview(&test_policy()).await.expect("preview") {
        CaptchaPreview::Widget { presentation } => {
            assert_eq!(
                presentation,
                aster_forge_captcha::CaptchaPresentation::Widget {
                    kind: aster_forge_captcha::CaptchaKind::Turnstile,
                    site_key: "site-key".to_owned(),
                }
            );
        }
        CaptchaPreview::Image { .. } => panic!("token provider previewed an image"),
    }
}

#[tokio::test]
async fn a_challenge_with_a_blank_id_or_answer_is_required() {
    let clock = test_clock();
    let kernel = make_kernel(memory_cache(), &clock, fixed_provider(), test_policy()).await;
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
}
