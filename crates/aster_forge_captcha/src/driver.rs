//! The provider shapes the kernel drives: a server-rendered image challenge and a client-side
//! widget token.

use std::sync::Arc;

use aster_forge_utils::net::ClientAddress;

use crate::error::{IssuedImage, Verdict};
use crate::kind::CaptchaKind;
use crate::options::ImageOptions;
use crate::{CaptchaPresentation, Result};

/// A server-rendered image challenge: the kernel stores the answer and checks it.
#[async_trait::async_trait]
pub trait ImageChallengeProvider: Send + Sync {
    /// Generates one challenge with `options`. The built-in
    /// [`ImageProvider`](crate::providers::image::ImageProvider) renders on the blocking thread pool.
    async fn render(&self, options: &ImageOptions) -> Result<IssuedImage>;
}

/// A client-side widget token: the browser obtains it from the provider, and the kernel asks
/// `verify` to validate it.
#[async_trait::async_trait]
pub trait TokenVerifier: Send + Sync {
    /// The provider kind.
    fn kind(&self) -> CaptchaKind;

    /// The public site key the widget is configured with.
    fn site_key(&self) -> &str;

    /// Validates one widget token for a request from `source`. A provider failure is an `Err`;
    /// a token the provider refused is `Ok(Verdict::Rejected)`.
    async fn verify(&self, token: &str, source: Option<ClientAddress>) -> Result<Verdict>;
}

/// A captcha provider: a server challenge or a client-side widget.
#[derive(Clone)]
pub enum CaptchaProvider {
    /// A server-rendered image challenge.
    Image(Arc<dyn ImageChallengeProvider>),
    /// A client-side widget token verified at the provider's API.
    Token(Arc<dyn TokenVerifier>),
}

impl CaptchaProvider {
    /// The provider kind.
    #[must_use]
    pub fn kind(&self) -> CaptchaKind {
        match self {
            Self::Image(_) => CaptchaKind::Image,
            Self::Token(verifier) => verifier.kind(),
        }
    }

    /// What the browser renders for this provider. A widget carries the verifier's public site
    /// key; the built-in [`TurnstileProvider`](crate::providers::turnstile::TurnstileProvider) refuses a
    /// blank one at construction.
    #[must_use]
    pub fn presentation(&self) -> CaptchaPresentation {
        match self {
            Self::Image(_) => CaptchaPresentation::Image,
            Self::Token(verifier) => CaptchaPresentation::Widget {
                kind: verifier.kind(),
                site_key: verifier.site_key().trim().to_owned(),
            },
        }
    }
}

impl std::fmt::Debug for CaptchaProvider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CaptchaProvider")
            .field("kind", &self.kind())
            .finish_non_exhaustive()
    }
}
