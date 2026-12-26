//! The CAPTCHA kernel: issuing, verifying and the cached server-challenge state.

use std::num::NonZeroU32;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use aster_forge_cache::{CacheBackend, CacheExt, GcraDecision, GcraLimit, GcraLimiter};
use aster_forge_captcha::{CaptchaPresentation, CaptchaProvider, CaptchaProviderError, Verdict};
use aster_forge_crypto::TokenHash;
use aster_forge_utils::net::ClientAddress;
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::time::TimeSource;
use serde::{Deserialize, Serialize};

use super::lifecycle::{self, AttemptBudget, Event, Outcome, State};
use super::policy::{CaptchaPolicy, CaptchaRequirement};

/// The longest widget token the kernel submits to a token verifier, in bytes.
pub const MAX_CAPTCHA_TOKEN_BYTES: usize = 2048;

/// The answer submitted for a challenge that the product demands.
#[derive(Clone, Copy)]
pub enum CaptchaProof<'a> {
    /// A server-rendered challenge: the challenge id and the submitted answer.
    Challenge {
        /// The challenge id returned by [`Captcha::challenge`].
        challenge_id: &'a str,
        /// The answer the user submitted.
        answer: &'a str,
    },
    /// A widget token the browser obtained from the provider.
    Token {
        /// The token.
        token: &'a str,
        /// The request's client address, resolved from the trusted proxies; the provider may
        /// check it (`remoteip`).
        source: Option<ClientAddress>,
    },
}

impl<'a> CaptchaProof<'a> {
    /// A challenge proof from submitted fields: `None` when either is missing or blank.
    #[must_use]
    pub fn challenge(challenge_id: Option<&'a str>, answer: Option<&'a str>) -> Option<Self> {
        let challenge_id = challenge_id?.trim();
        let answer = answer?.trim();
        if challenge_id.is_empty() || answer.is_empty() {
            return None;
        }
        Some(Self::Challenge {
            challenge_id,
            answer,
        })
    }

    /// A token proof from a submitted token and the request source: `None` when the token is
    /// missing or blank.
    #[must_use]
    pub fn token(token: Option<&'a str>, source: Option<ClientAddress>) -> Option<Self> {
        let token = token?.trim();
        if token.is_empty() {
            return None;
        }
        Some(Self::Token { token, source })
    }
}

impl std::fmt::Debug for CaptchaProof<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Challenge {
                challenge_id,
                answer: _,
            } => formatter
                .debug_struct("CaptchaProof::Challenge")
                .field("challenge_id_len", &challenge_id.len())
                .field("answer", &"<redacted>")
                .finish(),
            Self::Token { token: _, source } => formatter
                .debug_struct("CaptchaProof::Token")
                .field("token", &"<redacted>")
                .field("has_source", &source.is_some())
                .finish(),
        }
    }
}

/// The CAPTCHA policy as a product exposes it to its clients: the master switch, the effective
/// per-flow requirements and what the browser renders.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flow's requirement is an independent public switch, as in the product's own DTO"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicCaptchaPolicy {
    /// Whether CAPTCHA is enabled at all.
    pub enabled: bool,
    /// Whether login requires a challenge (effective: enabled and toggled).
    pub login_required: bool,
    /// Whether self-registration requires a challenge.
    pub register_required: bool,
    /// Whether accepting an invitation requires a challenge.
    pub invitation_accept_required: bool,
    /// Whether resending the registration activation mail requires a challenge.
    pub register_activation_resend_required: bool,
    /// What the browser renders for the active provider.
    pub presentation: CaptchaPresentation,
}

/// A CAPTCHA challenge issued to a client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptchaChallenge {
    /// The server-rendered image challenge: the client shows the image and submits the answer
    /// with the id.
    Image {
        /// The opaque challenge id.
        challenge_id: String,
        /// The image as a `data:image/jpeg;base64,...` URI.
        image_data_uri: String,
        /// The image's MIME type: `image/jpeg`.
        mime: &'static str,
        /// The challenge's lifetime in seconds.
        expires_in: u64,
    },
    /// A widget token provider: the browser renders the widget, and nothing is cached.
    Widget {
        /// What the browser renders (the kind and the public site key).
        presentation: CaptchaPresentation,
    },
}

/// A throwaway preview rendered for an administrator: nothing is cached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptchaPreview {
    /// A rendered image.
    Image {
        /// The image as a `data:image/jpeg;base64,...` URI.
        image_data_uri: String,
        /// The image's MIME type: `image/jpeg`.
        mime: &'static str,
    },
    /// A widget provider's presentation.
    Widget {
        /// What the browser renders.
        presentation: CaptchaPresentation,
    },
}

/// Why a CAPTCHA check failed. Products map the variants into their own error type:
/// `Required`, `Invalid` and `Expired` are client errors; `Unavailable` and `Clock` are server
/// errors.
#[derive(Debug, thiserror::Error)]
pub enum CaptchaError {
    /// The flow requires a CAPTCHA and the request carried no proof (or a blank one).
    #[error("captcha verification is required")]
    Required,
    /// The submitted answer or token is wrong.
    #[error("captcha answer is invalid")]
    Invalid,
    /// No live challenge: missing, already consumed, expired, or its attempt budget is spent.
    #[error("captcha challenge is expired")]
    Expired,
    /// The provider failed: a render or verification error. Never a silent pass.
    #[error("the captcha provider failed")]
    Unavailable(#[source] CaptchaProviderError),
    /// The wall clock reads before the Unix epoch.
    #[error("the clock is before the Unix epoch")]
    Clock,
}

impl CaptchaError {
    /// The variant as a static `snake_case` name, for DEBUG events.
    #[must_use]
    pub const fn kind_str(&self) -> &'static str {
        match self {
            Self::Required => "required",
            Self::Invalid => "invalid",
            Self::Expired => "expired",
            Self::Unavailable(_) => "unavailable",
            Self::Clock => "clock",
        }
    }
}

/// The cached state of one server-rendered challenge: only the answer's hash, never the answer.
#[derive(Debug, Clone, Deserialize, Serialize)]
struct ChallengeRecord {
    answer_hash: String,
    /// Unix seconds after which the challenge is expired.
    expires_at: i64,
    /// The GCRA refill period of this challenge's attempt budget, pinned to the TTL the policy
    /// had when it was issued: a later TTL change must not re-arm an in-flight challenge.
    budget_period_secs: u64,
}

/// The CAPTCHA kernel: issuing challenges, enforcing the per-flow requirements, and the cached
/// server-challenge state under one reverse-DNS namespace.
pub struct Captcha {
    cache: Arc<dyn CacheBackend>,
    limiter: GcraLimiter,
    clock: Arc<dyn TimeSource>,
    namespace: ReverseDns,
    provider: CaptchaProvider,
    policy: RwLock<CaptchaPolicy>,
}

impl std::fmt::Debug for Captcha {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Captcha")
            .field("kind", &self.provider.kind())
            .field("namespace", &self.namespace)
            .finish_non_exhaustive()
    }
}

impl Captcha {
    /// The kernel over `cache` (the challenge records), `limiter` (the attempt budgets, built on
    /// the same cache), the process's one `clock`, `namespace` (for example
    /// `com.astercosm.yggdrasil.captcha`; Forge owns the key layout inside it), `provider` and
    /// the initial `policy`.
    #[must_use]
    pub fn new(
        cache: Arc<dyn CacheBackend>,
        limiter: GcraLimiter,
        clock: Arc<dyn TimeSource>,
        namespace: ReverseDns,
        provider: CaptchaProvider,
        policy: CaptchaPolicy,
    ) -> Self {
        Self {
            cache,
            limiter,
            clock,
            namespace,
            provider,
            policy: RwLock::new(policy),
        }
    }

    /// Replaces the policy (a configuration reload). The next request uses it; a challenge
    /// already issued keeps the budget period it was issued with, and the attempt cap is read
    /// from the current policy.
    pub fn set_policy(&self, policy: CaptchaPolicy) {
        *self
            .policy
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = policy;
    }

    /// The policy in force.
    pub fn policy(&self) -> CaptchaPolicy {
        *self
            .policy
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The policy as the product exposes it to its clients.
    #[must_use]
    pub fn public_policy(&self) -> PublicCaptchaPolicy {
        let policy = self.policy();
        PublicCaptchaPolicy {
            enabled: policy.enabled,
            login_required: policy.requires(CaptchaRequirement::Login),
            register_required: policy.requires(CaptchaRequirement::Register),
            invitation_accept_required: policy.requires(CaptchaRequirement::InvitationAccept),
            register_activation_resend_required: policy
                .requires(CaptchaRequirement::RegisterActivationResend),
            presentation: self.provider.presentation(),
        }
    }

    /// Issues a challenge: an image rendered with the policy's image options and cached with its
    /// answer hash, or the widget descriptor for a token provider (nothing is cached).
    ///
    /// # Errors
    ///
    /// [`CaptchaError::Clock`] when the clock reads before the Unix epoch;
    /// [`CaptchaError::Unavailable`] when the image renderer fails.
    pub async fn challenge(&self) -> Result<CaptchaChallenge, CaptchaError> {
        let policy = self.policy();
        match &self.provider {
            CaptchaProvider::Token(_) => Ok(CaptchaChallenge::Widget {
                presentation: self.provider.presentation(),
            }),
            CaptchaProvider::Image(provider) => {
                let rendered = provider
                    .render(&policy.image)
                    .await
                    .map_err(CaptchaError::Unavailable)?;
                let now = self.now()?;
                let ttl = policy.ttl.as_secs();
                let expires_at = now.saturating_add(i64::try_from(ttl).unwrap_or(i64::MAX));
                let record = ChallengeRecord {
                    answer_hash: TokenHash::of(&normalize_answer(rendered.answer())).into(),
                    expires_at,
                    budget_period_secs: ttl,
                };
                let challenge_id = aster_forge_utils::id::new_short_token();
                let key = self.challenge_key(&challenge_id);
                self.cache.set(&key, &record, Some(ttl)).await;
                Ok(CaptchaChallenge::Image {
                    challenge_id,
                    image_data_uri: rendered.data_uri().to_owned(),
                    mime: rendered.mime(),
                    expires_in: ttl,
                })
            }
        }
    }

    /// Renders a throwaway preview with `policy` (an administrator's unsaved settings): nothing
    /// is cached and the active policy is unchanged.
    ///
    /// # Errors
    ///
    /// [`CaptchaError::Unavailable`] when the image renderer fails. A token provider's preview
    /// is its widget descriptor.
    pub async fn preview(&self, policy: &CaptchaPolicy) -> Result<CaptchaPreview, CaptchaError> {
        match &self.provider {
            CaptchaProvider::Token(_) => Ok(CaptchaPreview::Widget {
                presentation: self.provider.presentation(),
            }),
            CaptchaProvider::Image(provider) => {
                let rendered = provider
                    .render(&policy.image)
                    .await
                    .map_err(CaptchaError::Unavailable)?;
                Ok(CaptchaPreview::Image {
                    image_data_uri: rendered.data_uri().to_owned(),
                    mime: rendered.mime(),
                })
            }
        }
    }

    /// Enforces the CAPTCHA for `requirement`: a no-op while the policy does not require one
    /// (nothing is read or called), else the proof must pass.
    ///
    /// Call it at the product's route entry, before the login backoff, the credentials and any
    /// transaction: a request that fails the CAPTCHA must not feed the backoff.
    ///
    /// # Errors
    ///
    /// [`CaptchaError::Required`] when the policy requires a challenge and `proof` is absent;
    /// [`CaptchaError::Invalid`] for a wrong answer or token, a proof of the other provider
    /// shape, or a token longer than [`MAX_CAPTCHA_TOKEN_BYTES`];
    /// [`CaptchaError::Expired`] for a missing, consumed, expired, or budget-spent challenge;
    /// [`CaptchaError::Unavailable`] when the provider fails; [`CaptchaError::Clock`] before the
    /// Unix epoch.
    pub async fn verify_if_required(
        &self,
        requirement: CaptchaRequirement,
        proof: Option<CaptchaProof<'_>>,
    ) -> Result<(), CaptchaError> {
        let policy = self.policy();
        if !policy.requires(requirement) {
            return Ok(());
        }
        let result = self.verify(&policy, proof).await;
        let outcome = match &result {
            Ok(()) => "accepted",
            Err(error) => error.kind_str(),
        };
        aster_forge_logging::debug!(
            requirement = requirement.as_str(),
            outcome,
            "captcha verified"
        );
        result
    }

    async fn verify(
        &self,
        policy: &CaptchaPolicy,
        proof: Option<CaptchaProof<'_>>,
    ) -> Result<(), CaptchaError> {
        // A directly constructed proof may carry blank fields: treat them as absent, so every
        // blank input answers Required before touching the cache, the budget or a verifier.
        let proof = match proof {
            Some(CaptchaProof::Challenge {
                challenge_id,
                answer,
            }) => {
                let challenge_id = challenge_id.trim();
                let answer = answer.trim();
                if challenge_id.is_empty() || answer.is_empty() {
                    None
                } else {
                    Some(CaptchaProof::Challenge {
                        challenge_id,
                        answer,
                    })
                }
            }
            Some(CaptchaProof::Token { token, source }) => {
                let token = token.trim();
                if token.is_empty() {
                    None
                } else {
                    Some(CaptchaProof::Token { token, source })
                }
            }
            None => None,
        };
        match (&self.provider, proof) {
            (
                CaptchaProvider::Image(_),
                Some(CaptchaProof::Challenge {
                    challenge_id,
                    answer,
                }),
            ) => self.verify_challenge(policy, challenge_id, answer).await,
            (CaptchaProvider::Token(verifier), Some(CaptchaProof::Token { token, source })) => {
                if token.len() > MAX_CAPTCHA_TOKEN_BYTES {
                    return Err(CaptchaError::Invalid);
                }
                match verifier.verify(token, source).await {
                    Ok(Verdict::Accepted) => Ok(()),
                    Ok(Verdict::Rejected) => Err(CaptchaError::Invalid),
                    Err(error) => Err(CaptchaError::Unavailable(error)),
                }
            }
            (_, None) => Err(CaptchaError::Required),
            // A proof of the other provider shape is not a proof this provider can check.
            (_, Some(_)) => Err(CaptchaError::Invalid),
        }
    }

    async fn verify_challenge(
        &self,
        policy: &CaptchaPolicy,
        challenge_id: &str,
        answer: &str,
    ) -> Result<(), CaptchaError> {
        let key = self.challenge_key(challenge_id);
        let Some(record) = self.cache.get::<ChallengeRecord>(&key).await else {
            return Err(CaptchaError::Expired);
        };
        let now = self.now()?;
        if record.expires_at <= now {
            self.cache.delete(&key).await;
            return outcome_error(
                lifecycle::next(State::Elapsed, Event::Correct(AttemptBudget::Spent)).outcome,
            );
        }
        // Take one attempt before comparing the answer: a correct answer spends budget too, so
        // concurrent guesses cannot exceed `max_attempts` (the take only bounds acceptances).
        let budget = self.take_attempt(challenge_id, &record, policy).await;
        let correct = TokenHash::of(&normalize_answer(answer)) == record.answer_hash.as_str();
        if !correct {
            let transition = lifecycle::next(State::Open, Event::Wrong(budget));
            return outcome_error(transition.outcome);
        }
        if budget == AttemptBudget::Spent {
            // A racing request that did get a slot may still consume the record: do not delete
            // it here; every later attempt finds the spent bucket and answers expired.
            let transition = lifecycle::next(State::Open, Event::Correct(budget));
            return outcome_error(transition.outcome);
        }
        // Correct: consuming the record is the atomic take; a racing correct answer finds none.
        // The deadline is checked again after the take: the cache entry may outlive
        // `expires_at`, and a take that completes past it must answer expired.
        let taken: Option<ChallengeRecord> = self.cache.take(&key).await;
        let now_after = self.now()?;
        let state = match taken {
            Some(record) if record.expires_at > now_after => State::Open,
            Some(_) | None => State::Absent,
        };
        let transition = lifecycle::next(state, Event::Correct(budget));
        outcome_error(transition.outcome)
    }

    /// Takes one attempt from the challenge's attempt budget (one GCRA bucket per challenge,
    /// refilling at the period pinned at issuance, burst = the current policy's maximum). No
    /// decision reads as spent.
    async fn take_attempt(
        &self,
        challenge_id: &str,
        record: &ChallengeRecord,
        policy: &CaptchaPolicy,
    ) -> AttemptBudget {
        let attempts =
            NonZeroU32::try_from(policy.max_attempts.get::<u32>()).unwrap_or(NonZeroU32::MIN);
        let limit = GcraLimit::new(Duration::from_secs(record.budget_period_secs), attempts);
        let Ok(limit) = limit else {
            aster_forge_logging::warn!(
                "captcha attempt budget is invalid; treating the challenge as spent"
            );
            return AttemptBudget::Spent;
        };
        let bucket = format!("{}:attempts:{challenge_id}", self.namespace);
        match self.limiter.acquire(&bucket, limit, policy.fallback).await {
            Ok(outcome) => match outcome.decision() {
                GcraDecision::Allowed { remaining: 0 } => AttemptBudget::Last,
                GcraDecision::Allowed { .. } => AttemptBudget::More,
                GcraDecision::Limited { .. } | GcraDecision::Refused { .. } => {
                    aster_forge_logging::debug!("captcha attempt budget exhausted");
                    AttemptBudget::Spent
                }
            },
            Err(error) => {
                aster_forge_logging::debug!(
                    error = &error as &dyn std::error::Error,
                    "captcha attempt bucket gave no decision"
                );
                AttemptBudget::Spent
            }
        }
    }

    fn now(&self) -> Result<i64, CaptchaError> {
        crate::shared::time::unix_seconds(&*self.clock).map_err(|_ignored| CaptchaError::Clock)
    }

    fn challenge_key(&self, challenge_id: &str) -> String {
        format!("{}:challenge:{challenge_id}", self.namespace)
    }
}

const fn outcome_error(outcome: Outcome) -> Result<(), CaptchaError> {
    match outcome {
        Outcome::Accepted => Ok(()),
        Outcome::Invalid => Err(CaptchaError::Invalid),
        Outcome::Expired => Err(CaptchaError::Expired),
    }
}

/// The answer normalization the stored hash is taken of: trimmed, inner whitespace dropped and
/// ASCII upper-cased.
fn normalize_answer(answer: &str) -> String {
    answer
        .trim()
        .chars()
        .filter(|value| !value.is_whitespace())
        .collect::<String>()
        .to_ascii_uppercase()
}
