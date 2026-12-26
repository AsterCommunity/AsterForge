//! The built-in server-rendered image driver (`captcha-rs`).

use crate::Result;
use crate::error::CaptchaProviderError;
use crate::error::{ImageRenderError, IssuedImage};
use crate::options::ImageOptions;
use crate::provider::ImageChallengeProvider;

/// The alphabet generated answers use: digits and uppercase letters that cannot be confused.
const CAPTCHA_CHARSET: &[char] = &[
    '2', '3', '4', '5', '6', '7', '8', '9', 'A', 'C', 'D', 'E', 'F', 'G', 'H', 'J', 'K', 'M', 'N',
    'P', 'Q', 'R', 'T', 'W', 'X', 'Y',
];

/// The rendered image width in pixels.
const IMAGE_WIDTH: u32 = 180;

/// The built-in image renderer: generates a text challenge and encodes it as a JPEG data URI.
#[derive(Debug, Clone, Copy, Default)]
pub struct ImageProvider;

impl ImageProvider {
    /// A renderer with the built-in parameter table.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait::async_trait]
impl ImageChallengeProvider for ImageProvider {
    /// Renders on the blocking thread pool so the CPU-bound drawing never stalls async workers;
    /// the caller needs a Tokio runtime with the I/O and time drivers enabled.
    async fn render(&self, options: &ImageOptions) -> Result<IssuedImage> {
        let options = *options;
        tokio::task::spawn_blocking(move || render(&options))
            .await
            .map_err(|_ignored| render_error(ImageRenderError::Other))?
    }
}

fn render(options: &ImageOptions) -> Result<IssuedImage> {
    let render = options.preset.render_params();
    let length = options.length.get::<usize>();
    // The render parameters are fixed per preset, so each value fits; saturating keeps the
    // conversion total without a fallible path.
    let compression = u8::try_from(render.compression).unwrap_or(u8::MAX);
    let interference_lines = usize::try_from(render.interference_lines).unwrap_or(usize::MAX);
    let interference_ellipses = usize::try_from(render.interference_ellipses).unwrap_or(usize::MAX);
    let challenge = captcha_rs::TextEngine::builder()
        .length(length)
        .chars(CAPTCHA_CHARSET.to_vec())
        .width(IMAGE_WIDTH)
        .height(render.height)
        .complexity(render.complexity)
        .interference_lines(interference_lines)
        .interference_ellipses(interference_ellipses)
        .distortion(render.distortion)
        .generate();
    let data_uri = challenge.to_jpeg_data_uri(compression).map_err(|error| {
        #[expect(
            clippy::wildcard_enum_match_arm,
            reason = "captcha-rs's error is non_exhaustive"
        )]
        let kind = match error {
            captcha_rs::CaptchaError::Encoding(_) => ImageRenderError::Encoding,
            captcha_rs::CaptchaError::InvalidParameter(_) => ImageRenderError::InvalidParameter,
            _ => ImageRenderError::Other,
        };
        render_error(kind)
    })?;
    Ok(IssuedImage::new(challenge.answer(), data_uri))
}

const fn render_error(kind: ImageRenderError) -> CaptchaProviderError {
    CaptchaProviderError::Render(kind)
}
