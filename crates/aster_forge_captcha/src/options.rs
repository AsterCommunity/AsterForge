//! Options and bounded settings for the server-rendered image challenge.

use aster_forge_config::system::{ConfigValueType, SettingValue};
use aster_forge_macros::str_enum;
use aster_forge_utils::setting::{Bounded, Bounds, CountBounds};

str_enum! {
    /// Difficulty preset for CAPTCHA image rendering; maps to concrete render parameters via
    /// [`CaptchaRenderPreset::render_params`].
    pub enum CaptchaRenderPreset {
        /// Low distortion, generous letter spacing: easiest for humans.
        Readable => "readable",
        /// Middle ground between readability and bot resistance (the default).
        Balanced => "balanced",
        /// Heavy distortion, noise, and compression: hardest to solve.
        Hardened => "hardened",
    }
}

impl SettingValue for CaptchaRenderPreset {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::StringEnum;
}

/// Concrete image render parameters selected by a preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptchaRenderParams {
    /// Captcha image height in pixels.
    pub height: u32,
    /// Text complexity level (letter style/overlap) used by the renderer.
    pub complexity: u32,
    /// JPEG compression quality (0-100); lower quality adds noise.
    pub compression: u32,
    /// Number of interference lines drawn across the image.
    pub interference_lines: u32,
    /// Number of interference ellipses drawn across the image.
    pub interference_ellipses: u32,
    /// Text distortion intensity level applied by the renderer.
    pub distortion: u32,
}

impl CaptchaRenderPreset {
    /// Concrete image render parameters (height, noise, distortion, JPEG compression) for this
    /// preset: the values the product's admin-visible presets have always used.
    #[must_use]
    pub const fn render_params(self) -> CaptchaRenderParams {
        match self {
            Self::Readable => CaptchaRenderParams {
                height: 54,
                complexity: 1,
                compression: 86,
                interference_lines: 1,
                interference_ellipses: 0,
                distortion: 1,
            },
            Self::Balanced => CaptchaRenderParams {
                height: 58,
                complexity: 2,
                compression: 78,
                interference_lines: 2,
                interference_ellipses: 1,
                distortion: 2,
            },
            Self::Hardened => CaptchaRenderParams {
                height: 64,
                complexity: 4,
                compression: 58,
                interference_lines: 4,
                interference_ellipses: 3,
                distortion: 4,
            },
        }
    }
}

/// The character count of one rendered challenge: 4 to 8 characters.
#[derive(Debug)]
pub enum CaptchaLengthBounds {}

impl Bounds for CaptchaLengthBounds {
    const MIN: u64 = 4;
    const MAX: u64 = 8;
    const NAME: &'static str = "captcha length (characters)";
}

impl CountBounds for CaptchaLengthBounds {}

/// A value of [`CaptchaLengthBounds`]. A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const TOO_LONG: aster_forge_captcha::CaptchaLength = aster_forge_captcha::CaptchaLength::new::<9>();
/// ```
///
/// ```compile_fail,E0080
/// const TOO_SHORT: aster_forge_captcha::CaptchaLength = aster_forge_captcha::CaptchaLength::new::<3>();
/// ```
pub type CaptchaLength = Bounded<CaptchaLengthBounds>;

/// Options the image renderer generates a challenge with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub struct ImageOptions {
    /// Render preset controlling image height, noise, distortion and JPEG quality.
    pub preset: CaptchaRenderPreset,
    /// Number of characters in the answer.
    pub length: CaptchaLength,
}

impl Default for ImageOptions {
    fn default() -> Self {
        Self {
            preset: CaptchaRenderPreset::Balanced,
            length: CaptchaLength::new::<5>(),
        }
    }
}
