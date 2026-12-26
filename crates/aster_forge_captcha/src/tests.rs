//! Unit tests of the shared driver types: presets, bounded settings, redaction and proofs.
use aster_forge_config::system::SettingValue;
use aster_forge_utils::setting::Bounds;

use crate::*;

#[test]
fn presets_map_to_their_fixed_render_parameters() {
    let readable = CaptchaRenderPreset::Readable.render_params();
    assert_eq!(
        (readable.height, readable.complexity, readable.compression),
        (54, 1, 86)
    );
    assert_eq!(
        (
            readable.interference_lines,
            readable.interference_ellipses,
            readable.distortion
        ),
        (1, 0, 1)
    );
    let balanced = CaptchaRenderPreset::Balanced.render_params();
    assert_eq!(
        (balanced.height, balanced.complexity, balanced.compression),
        (58, 2, 78)
    );
    assert_eq!(
        (
            balanced.interference_lines,
            balanced.interference_ellipses,
            balanced.distortion
        ),
        (2, 1, 2)
    );
    let hardened = CaptchaRenderPreset::Hardened.render_params();
    assert_eq!(
        (hardened.height, hardened.complexity, hardened.compression),
        (64, 4, 58)
    );
    assert_eq!(
        (
            hardened.interference_lines,
            hardened.interference_ellipses,
            hardened.distortion
        ),
        (4, 3, 4)
    );
}

#[test]
fn the_preset_reads_its_three_names_and_refuses_others() {
    assert_eq!(
        "readable".parse::<CaptchaRenderPreset>(),
        Ok(CaptchaRenderPreset::Readable)
    );
    assert_eq!(
        "balanced".parse::<CaptchaRenderPreset>(),
        Ok(CaptchaRenderPreset::Balanced)
    );
    assert_eq!(
        "hardened".parse::<CaptchaRenderPreset>(),
        Ok(CaptchaRenderPreset::Hardened)
    );
    assert!("extreme".parse::<CaptchaRenderPreset>().is_err());
    assert!(r#"["readable"]"#.parse::<CaptchaRenderPreset>().is_err());
    assert_eq!(CaptchaRenderPreset::ALL.len(), 3);
    assert_eq!(CaptchaRenderPreset::Balanced.to_string(), "balanced");
    assert_eq!(
        CaptchaRenderPreset::VALUE_TYPE,
        aster_forge_config::system::ConfigValueType::StringEnum
    );
}

#[test]
fn the_length_is_bounded_four_to_eight() {
    assert_eq!(CaptchaLength::try_from(4).map(u64::from), Ok(4));
    assert_eq!(CaptchaLength::try_from(8).map(u64::from), Ok(8));
    assert!(CaptchaLength::try_from(3).is_err());
    assert!(CaptchaLength::try_from(9).is_err());
    assert_eq!(CaptchaLengthBounds::NAME, "captcha length (characters)");
}

#[test]
fn the_kind_has_stable_wire_values() {
    assert_eq!(CaptchaKind::Image.as_str(), "image");
    assert_eq!(CaptchaKind::Turnstile.as_str(), "turnstile");
    assert_eq!(
        "turnstile".parse::<CaptchaKind>(),
        Ok(CaptchaKind::Turnstile)
    );
    assert!("hcaptcha".parse::<CaptchaKind>().is_err());
}

#[test]
fn an_issued_image_hides_its_answer_in_debug() {
    let image = IssuedImage::new("ANSWER", "data:image/jpeg;base64,AAAA");
    let debug = format!("{image:?}");
    assert!(!debug.contains("ANSWER"), "{debug}");
    assert_eq!(image.answer(), "ANSWER");
    assert_eq!(image.data_uri(), "data:image/jpeg;base64,AAAA");
    assert_eq!(image.mime(), "image/jpeg");
}

#[test]
fn provider_error_display_is_fixed_text() {
    let invalid = CaptchaProviderError::InvalidInput {
        field: "site_key",
        problem: CaptchaFieldProblem::Empty,
    };
    assert_eq!(invalid.to_string(), "site_key must not be empty");
    assert_eq!(invalid.kind_str(), "invalid_input");
    let render = CaptchaProviderError::Render(ImageRenderError::Encoding);
    assert_eq!(
        render.to_string(),
        "the captcha image could not be rendered"
    );
    assert_eq!(render.kind_str(), "render");
}

#[test]
fn the_default_image_options_are_balanced_five() {
    assert_eq!(
        ImageOptions::default().preset,
        CaptchaRenderPreset::Balanced
    );
    assert_eq!(ImageOptions::default().length.get::<u64>(), 5);
}
