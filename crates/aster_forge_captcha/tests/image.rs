//! The built-in image renderer: a JPEG data URI, the requested length and the shared charset.
#![cfg(feature = "image")]

use aster_forge_captcha::providers::image::ImageProvider;
use aster_forge_captcha::{
    CaptchaLength, CaptchaRenderPreset, ImageChallengeProvider, ImageOptions,
};

fn options(preset: CaptchaRenderPreset, length: u8) -> ImageOptions {
    let length = match length {
        4 => CaptchaLength::new::<4>(),
        5 => CaptchaLength::new::<5>(),
        6 => CaptchaLength::new::<6>(),
        7 => CaptchaLength::new::<7>(),
        _ => CaptchaLength::new::<8>(),
    };
    ImageOptions { preset, length }
}

#[tokio::test]
async fn renders_a_jpeg_data_uri_with_the_requested_length_and_charset() {
    let image = ImageProvider::new()
        .render(&options(CaptchaRenderPreset::Balanced, 5))
        .await
        .expect("render");
    assert!(image.data_uri().starts_with("data:image/jpeg;base64,"));
    assert_eq!(image.mime(), "image/jpeg");
    assert_eq!(image.answer().chars().count(), 5);
    assert!(
        image
            .answer()
            .chars()
            .all(|c| "23456789ACDEFGHJKLMNPQRTWXY".contains(c)),
        "{}",
        image.answer()
    );
    let debug = format!("{image:?}");
    assert!(!debug.contains(image.answer()), "{debug}");
}

#[tokio::test]
async fn every_preset_and_length_renders() {
    for preset in CaptchaRenderPreset::ALL.iter().copied() {
        for length in [4, 5, 6, 7, 8] {
            let image = ImageProvider::new()
                .render(&options(preset, length))
                .await
                .expect("render");
            assert_eq!(image.answer().chars().count(), usize::from(length));
            assert!(image.data_uri().len() > 100);
        }
    }
}
