use std::collections::HashSet;
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use aster_forge_crypto::{MasterKey, SecretContext};

use super::*;

const RFC_SECRET: &[u8] = b"12345678901234567890";
const CONTEXT: SecretContext = SecretContext::new("product:mfa-secret:v1");

fn rfc() -> TotpSecret {
    TotpSecret::from_bytes(RFC_SECRET).unwrap()
}

/// Replay marker of one factor, with the atomic conditional update the trait
/// requires.
#[derive(Default)]
struct MemorySteps {
    last: Mutex<Option<i64>>,
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl TotpStepStore for MemorySteps {
    type Error = Infallible;

    async fn advance_step(&self, step: TotpStep) -> Result<StepAdvance, Infallible> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        tokio::task::yield_now().await;
        let mut last = self.last.lock().unwrap();
        if last.is_some_and(|last| last >= step.value()) {
            return Ok(StepAdvance::NotLater);
        }
        *last = Some(step.value());
        Ok(StepAdvance::Advanced)
    }
}

#[test]
fn rfc_6238_sha1_vectors_truncated_to_six_digits() {
    let secret = rfc();
    for (time, code) in [
        (59, "287082"),
        (1_111_111_109, "081804"),
        (1_111_111_111, "050471"),
        (1_234_567_890, "005924"),
        (2_000_000_000, "279037"),
        (20_000_000_000, "353130"),
    ] {
        assert_eq!(secret.code_for_time(time).as_deref(), Some(code), "{time}");
        assert_eq!(
            matching_step(&secret, code, time),
            Some(TotpStep::new(time / 30)),
            "{time}"
        );
    }
    assert_eq!(secret.code_for_time(-1), None);
}

#[test]
fn the_skew_window_is_one_step_either_side_and_no_more() {
    let secret = rfc();
    let step = 1_000_i64;
    let code = secret.code_at(u64::try_from(step).unwrap()).unwrap();
    for (now, accepted) in [
        ((step - 1) * 30 - 1, false),
        ((step - 1) * 30, true),
        (step * 30, true),
        ((step + 1) * 30 + 29, true),
        ((step + 2) * 30 - 1, true),
        ((step + 2) * 30, false),
    ] {
        assert_eq!(
            matching_step(&secret, &code, now),
            accepted.then_some(TotpStep::new(step)),
            "now {now}"
        );
    }
}

#[test]
fn malformed_codes_negative_time_and_other_secrets_never_match() {
    let secret = rfc();
    for code in ["", "28708", "2870822", "28708a", "２８７０８２", "-28708"] {
        assert_eq!(matching_step(&secret, code, 59), None, "{code:?}");
    }
    assert_eq!(
        matching_step(&secret, " 287 082\t", 59),
        Some(TotpStep::new(1)),
        "inner and surrounding whitespace is ignored"
    );
    assert_eq!(matching_step(&secret, "287082", -1), None);
    let other = TotpSecret::from_bytes(b"abcdefghijklmnopqrst").unwrap();
    assert_eq!(matching_step(&other, "287082", 59), None);
    // Time step zero works.
    let code = secret.code_for_time(0).unwrap();
    assert_eq!(matching_step(&secret, &code, 0), Some(TotpStep::new(0)));
}

#[tokio::test]
async fn a_used_step_never_verifies_twice_and_earlier_steps_are_refused_after_it() {
    let secret = rfc();
    let store = MemorySteps::default();
    let now = 1_111_111_111;
    let current = secret.code_for_time(now).unwrap();
    let previous = secret.code_for_time(now - 30).unwrap();
    assert_eq!(
        verify_totp(&secret, &current, now, &store).await.unwrap(),
        FactorCheck::Accepted
    );
    assert_eq!(
        verify_totp(&secret, &current, now, &store).await.unwrap(),
        FactorCheck::Rejected
    );
    assert_eq!(
        verify_totp(&secret, &previous, now, &store).await.unwrap(),
        FactorCheck::Rejected,
        "an earlier step after a later one"
    );
    let next = secret.code_for_time(now + 30).unwrap();
    assert_eq!(
        verify_totp(&secret, &next, now + 30, &store).await.unwrap(),
        FactorCheck::Accepted
    );
    // Malformed and wrong codes never reach the store.
    let calls = store.calls.load(Ordering::SeqCst);
    assert_eq!(
        verify_totp(&secret, "12ab56", now, &store).await.unwrap(),
        FactorCheck::Rejected
    );
    assert_eq!(
        verify_totp(&secret, "000000", 59, &store).await.unwrap(),
        FactorCheck::Rejected
    );
    assert_eq!(store.calls.load(Ordering::SeqCst), calls);
}

#[tokio::test]
async fn concurrent_verifications_of_one_code_have_exactly_one_winner() {
    let secret = rfc();
    let store = Arc::new(MemorySteps::default());
    let code = secret.code_for_time(59).unwrap();
    let attempts: Vec<_> = (0..16)
        .map(|_| {
            let (secret, store, code) = (secret.clone(), Arc::clone(&store), code.clone());
            tokio::spawn(async move {
                verify_totp(&secret, &code, 59, &*store).await.unwrap() == FactorCheck::Accepted
            })
        })
        .collect();
    let mut winners = 0;
    for attempt in attempts {
        winners += usize::from(attempt.await.unwrap());
    }
    assert_eq!(winners, 1);
}

#[test]
fn secrets_validate_length_and_base32() {
    assert!(TotpSecret::from_bytes(&[7; 15]).is_err());
    assert!(TotpSecret::from_bytes(&[7; 16]).is_ok());
    assert!(TotpSecret::from_bytes(&[7; 64]).is_ok());
    assert!(TotpSecret::from_bytes(&[7; 65]).is_err());
    let generated = TotpSecret::generate();
    assert_eq!(generated.expose_bytes().len(), TOTP_SECRET_BYTES);
    assert_ne!(
        generated.expose_bytes(),
        TotpSecret::generate().expose_bytes()
    );

    let encoded = rfc().to_base32();
    assert_eq!(encoded.as_str(), "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ");
    for variant in [
        "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ",
        "gezdgnbvgy3tqojqgezdgnbvgy3tqojq",
        " GEZD GNBV GY3T QOJQ GEZD GNBV GY3T QOJQ ",
    ] {
        assert_eq!(
            TotpSecret::from_base32(variant).unwrap().expose_bytes(),
            RFC_SECRET
        );
    }
    for invalid in ["GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJ1", "GEZDGNBV=", "", "AAAA"] {
        assert!(TotpSecret::from_base32(invalid).is_err(), "{invalid:?}");
    }
}

#[test]
fn provisioning_uris_follow_the_key_uri_format() {
    assert_eq!(
        rfc()
            .provisioning_uri("Aster Drive", "alice@example.com")
            .unwrap()
            .as_str(),
        "otpauth://totp/Aster%20Drive:alice%40example%2Ecom?\
         secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&issuer=Aster%20Drive&algorithm=SHA1&digits=6&period=30"
    );
    for (issuer, account) in [
        ("Aster", "alice:admin"),
        ("A:B", "alice"),
        ("", "alice"),
        ("Aster", ""),
    ] {
        assert!(
            matches!(
                rfc().provisioning_uri(issuer, account),
                Err(MfaError::InvalidLabel)
            ),
            "{issuer:?} {account:?}"
        );
    }
}

#[test]
fn sealed_secrets_round_trip_bind_their_aad_and_follow_key_rotation() {
    let old = MasterKey::generate();
    let new = MasterKey::generate();
    let sealer = SecretSealer::new(CONTEXT, old.clone());
    let envelope = rfc().seal(&sealer, b"mfa_factor:7:totp").unwrap();
    let (opened, needs_reseal) =
        TotpSecret::open(&sealer, b"mfa_factor:7:totp", &envelope).unwrap();
    assert_eq!(opened.expose_bytes(), RFC_SECRET);
    assert!(!needs_reseal);
    assert!(matches!(
        TotpSecret::open(&sealer, b"mfa_factor:8:totp", &envelope),
        Err(MfaError::Envelope(_))
    ));
    let rotated = SecretSealer::new(CONTEXT, new).with_previous(old);
    let (opened, needs_reseal) =
        TotpSecret::open(&rotated, b"mfa_factor:7:totp", &envelope).unwrap();
    assert_eq!(opened.expose_bytes(), RFC_SECRET);
    assert!(needs_reseal);
    // A sealed value that is not a valid secret is rejected.
    let short = sealer.seal(b"aad", &[1; 8]).unwrap();
    assert!(matches!(
        TotpSecret::open(&sealer, b"aad", &short),
        Err(MfaError::InvalidSecret)
    ));
}

/// One account's recovery codes, with the atomic conditional update the
/// trait requires.
struct MemoryCodes {
    unused: Mutex<HashSet<String>>,
    calls: AtomicUsize,
}

impl MemoryCodes {
    fn new(codes: &RecoveryCodes) -> Self {
        Self {
            unused: Mutex::new(
                codes
                    .hashes()
                    .iter()
                    .map(|hash| hash.as_str().to_string())
                    .collect(),
            ),
            calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait::async_trait]
impl RecoveryCodeStore for MemoryCodes {
    type Error = Infallible;

    async fn consume(&self, hash: &RecoveryCodeHash) -> Result<RecoveryCodeUse, Infallible> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        tokio::task::yield_now().await;
        Ok(if self.unused.lock().unwrap().remove(hash.as_str()) {
            RecoveryCodeUse::Consumed
        } else {
            RecoveryCodeUse::Unavailable
        })
    }
}

#[test]
fn recovery_code_generation_bounds_format_and_uniqueness() {
    assert!(matches!(
        RecoveryCodes::generate(0),
        Err(MfaError::InvalidCount)
    ));
    assert!(matches!(
        RecoveryCodes::generate(MAX_RECOVERY_CODES + 1),
        Err(MfaError::InvalidCount)
    ));
    assert_eq!(RecoveryCodes::generate(1).unwrap().codes().len(), 1);
    let codes = RecoveryCodes::generate(MAX_RECOVERY_CODES).unwrap();
    assert_eq!(codes.codes().len(), MAX_RECOVERY_CODES);
    assert_eq!(codes.hashes().len(), MAX_RECOVERY_CODES);
    let distinct: HashSet<_> = codes.codes().into_iter().collect();
    assert_eq!(distinct.len(), MAX_RECOVERY_CODES);
    for (code, hash) in codes.codes().into_iter().zip(codes.hashes()) {
        assert_eq!(code.len(), 19);
        assert_eq!(code.matches('-').count(), 3);
        assert!(
            code.bytes()
                .all(|byte| byte == b'-' || BASE32_ALPHABET.contains(&byte))
        );
        assert_eq!(RecoveryCodeHash::from_input(code).as_ref(), Some(hash));
        assert_eq!(hash.as_str().len(), 64);
        assert!(!hash.as_str().contains(&code.replace('-', "")));
    }
    let debug = format!("{codes:?} {:?}", codes.hashes()[0]);
    assert!(!debug.contains(codes.codes()[0]) && !debug.contains(codes.hashes()[0].as_str()));
}

#[test]
fn recovery_code_input_is_normalized_and_malformed_input_rejected() {
    let canonical = RecoveryCodeHash::from_input("ABCD-EFGH-IJKL-MNOP").unwrap();
    for variant in [
        "abcd-efgh-ijkl-mnop",
        "ABCDEFGHIJKLMNOP",
        " abcd efgh ijkl mnop ",
        "AB-CD-EF-GH-IJ-KL-MN-OP",
    ] {
        assert_eq!(
            RecoveryCodeHash::from_input(variant).as_ref(),
            Some(&canonical),
            "{variant}"
        );
    }
    for invalid in [
        "",
        "ABCD-EFGH-IJKL-MNO",
        "ABCD-EFGH-IJKL-MNOPQ",
        "ABCD-EFGH-IJKL-MNO1",
        "ABCD-EFGH-IJKL-MNO8",
        "ABCD-EFGH-IJKL-MNO0",
        "ABCD_EFGH_IJKL_MNOP",
    ] {
        assert!(
            RecoveryCodeHash::from_input(invalid).is_none(),
            "{invalid:?}"
        );
    }
    assert_eq!(
        RecoveryCodeHash::from_stored(canonical.as_str().to_string()),
        canonical
    );
}

#[tokio::test]
async fn a_recovery_code_is_consumed_once_and_never_for_another_account() {
    let alice_codes = RecoveryCodes::generate(3).unwrap();
    let bob_codes = RecoveryCodes::generate(3).unwrap();
    let alice = MemoryCodes::new(&alice_codes);
    let bob = MemoryCodes::new(&bob_codes);
    let code = alice_codes.codes()[1].to_lowercase();
    assert_eq!(
        verify_recovery_code(&code, &bob).await.unwrap(),
        FactorCheck::Rejected
    );
    assert_eq!(
        verify_recovery_code(&code, &alice).await.unwrap(),
        FactorCheck::Accepted
    );
    assert_eq!(
        verify_recovery_code(&code, &alice).await.unwrap(),
        FactorCheck::Rejected,
        "used twice"
    );
    assert_eq!(
        verify_recovery_code(alice_codes.codes()[0], &alice)
            .await
            .unwrap(),
        FactorCheck::Accepted
    );
    let calls = alice.calls.load(Ordering::SeqCst);
    assert_eq!(
        verify_recovery_code("not-a-code", &alice).await.unwrap(),
        FactorCheck::Rejected
    );
    assert_eq!(
        alice.calls.load(Ordering::SeqCst),
        calls,
        "malformed input skips the store"
    );
}

#[tokio::test]
async fn concurrent_uses_of_one_recovery_code_have_exactly_one_winner() {
    let codes = RecoveryCodes::generate(2).unwrap();
    let store = Arc::new(MemoryCodes::new(&codes));
    let code = codes.codes()[0].to_string();
    let attempts: Vec<_> = (0..16)
        .map(|_| {
            let (store, code) = (Arc::clone(&store), code.clone());
            tokio::spawn(async move {
                verify_recovery_code(&code, &*store).await.unwrap() == FactorCheck::Accepted
            })
        })
        .collect();
    let mut winners = 0;
    for attempt in attempts {
        winners += usize::from(attempt.await.unwrap());
    }
    assert_eq!(winners, 1);
}

#[test]
fn secrets_and_errors_are_redacted() {
    let secret = rfc();
    assert_eq!(format!("{secret:?}"), "TotpSecret(..)");
    for error in [MfaError::InvalidSecret, MfaError::InvalidCount] {
        assert!(!error.to_string().contains("1234567890"));
    }
}

fn budget(
    now: i64,
    cache: &Arc<dyn aster_forge_cache::CacheBackend>,
) -> SecondFactorVerifier<crate::FixedClock> {
    SecondFactorVerifier::new(crate::LoginBackoff::with_clock(
        Arc::clone(cache),
        "test:mfa",
        crate::LoginBackoffPolicy::new(3, 900, 900, 900).unwrap(),
        crate::FixedClock::new(now),
    ))
}

/// A burst of attempts reserves before verifying: exactly the budget reaches
/// the store, the rest are refused untouched. The code matches (a replayed
/// step), so every admitted attempt does reach the store.
#[tokio::test]
async fn a_concurrent_burst_reaches_the_store_at_most_budget_times() {
    const ATTEMPTS: usize = 12;
    let cache: Arc<dyn aster_forge_cache::CacheBackend> =
        Arc::new(aster_forge_cache::MemoryCache::new(3_600));
    let verifier = Arc::new(budget(1_000, &cache));
    let secret = rfc();
    // Step 1 (t = 59) was used already: its right code is a replay.
    let store = Arc::new(MemorySteps {
        last: Mutex::new(Some(1)),
        ..MemorySteps::default()
    });
    let account = BackoffAccount::new(7);
    let start = Arc::new(tokio::sync::Barrier::new(ATTEMPTS));
    let attempts: Vec<_> = (0..ATTEMPTS)
        .map(|_| {
            let (verifier, secret, store, account, start) = (
                Arc::clone(&verifier),
                secret.clone(),
                Arc::clone(&store),
                account.clone(),
                Arc::clone(&start),
            );
            tokio::spawn(async move {
                let _ = start.wait().await;
                verifier
                    .verify_totp(&account, &secret, "287082", 59, &*store)
                    .await
                    .unwrap()
            })
        })
        .collect();
    let mut backoffs = 0;
    for attempt in attempts {
        if matches!(attempt.await.unwrap(), SecondFactorOutcome::Backoff { .. }) {
            backoffs += 1;
        }
    }
    assert_eq!(backoffs, ATTEMPTS - 3);
    assert_eq!(
        store.calls.load(Ordering::SeqCst),
        3,
        "exactly the budget reaches the store"
    );
}

/// Once the budget is spent, even the owner's right code is refused without
/// advancing its step, so it still works after the backoff.
#[tokio::test]
async fn a_spent_budget_never_burns_the_owners_code() {
    let cache: Arc<dyn aster_forge_cache::CacheBackend> =
        Arc::new(aster_forge_cache::MemoryCache::new(3_600));
    let verifier = budget(1_000, &cache);
    let secret = rfc();
    let store = MemorySteps::default();
    let account = BackoffAccount::new(7);
    let right = secret.code_for_time(59).unwrap();
    let wrong = if right == "000000" {
        "000001"
    } else {
        "000000"
    };
    for _ in 0..3 {
        assert_eq!(
            verifier
                .verify_totp(&account, &secret, wrong, 59, &store)
                .await
                .unwrap(),
            SecondFactorOutcome::Rejected
        );
    }
    assert!(matches!(
        verifier
            .verify_totp(&account, &secret, &right, 59, &store)
            .await
            .unwrap(),
        SecondFactorOutcome::Backoff { .. }
    ));
    assert_eq!(
        *store.last.lock().unwrap(),
        None,
        "the step was not advanced"
    );
    // The budget is per counting window: once its epochs have passed, the
    // owner's code (never consumed) is accepted.
    let later = budget(1_000 + 3 * 900, &cache);
    assert_eq!(
        later
            .verify_totp(&account, &secret, &right, 59, &store)
            .await
            .unwrap(),
        SecondFactorOutcome::Accepted
    );
    // An acceptance clears the budget; another account is untouched.
    let codes = RecoveryCodes::generate(1).unwrap();
    let recovery = MemoryCodes::new(&codes);
    assert_eq!(
        later
            .verify_recovery_code(&BackoffAccount::new(8), codes.codes()[0], &recovery)
            .await
            .unwrap(),
        SecondFactorOutcome::Accepted
    );
}
