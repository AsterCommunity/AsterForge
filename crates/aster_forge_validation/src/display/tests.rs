use super::{DisplayText, PublicAssetUrl, TextBounds, is_public_asset_url};

enum Title {}
impl TextBounds for Title {
    const MAX_BYTES: usize = 20;
    const NAME: &'static str = "title";
}

enum Favicon {}
impl TextBounds for Favicon {
    const MAX_BYTES: usize = 2048;
    const NAME: &'static str = "favicon";
}

fn stored<T: std::str::FromStr<Err = crate::ValidationError> + std::fmt::Display>(
    value: &str,
) -> String {
    value.parse::<T>().unwrap().to_string()
}

#[test]
fn display_text_trims_allows_empty_and_rejects_control_characters() {
    assert_eq!(stored::<DisplayText<Title>>("  Aster  "), "Aster");
    assert_eq!(stored::<DisplayText<Title>>("  "), "");
    assert_eq!(
        "  ".parse::<DisplayText<Title>>().unwrap(),
        DisplayText::default()
    );
    assert_eq!(stored::<DisplayText<Title>>(&"a".repeat(20)).len(), 20);
    assert!("a".repeat(21).parse::<DisplayText<Title>>().is_err());
    assert!("hello\nworld".parse::<DisplayText<Title>>().is_err());
    assert_eq!(DisplayText::<Title>::default().as_str(), "");
    // The stored form parses back unchanged.
    assert_eq!(stored::<DisplayText<Title>>("Aster"), "Aster");
}

#[test]
fn public_asset_url_trims_allows_empty_and_rejects_invalid_values() {
    assert_eq!(
        stored::<PublicAssetUrl<Favicon>>("  /assets/icon.svg?v=1  "),
        "/assets/icon.svg?v=1"
    );
    assert_eq!(stored::<PublicAssetUrl<Favicon>>("  "), "");
    for refused in [
        "https://cdn.example.com/icon 1.svg",
        "javascript:alert(1)",
        "icons/favicon.svg",
    ] {
        assert!(
            refused.parse::<PublicAssetUrl<Favicon>>().is_err(),
            "{refused}"
        );
    }
    assert!(is_public_asset_url("/favicon.svg"));
    assert!(is_public_asset_url("https://cdn.example.com/favicon.svg"));
    assert!(is_public_asset_url("http://cdn.example.com/favicon.svg"));
    assert!(!is_public_asset_url("favicon.svg"));
}

use crate::ValidationErrorKind;
use crate::tests::assert_log_safe;

enum BrandingTitle {}
impl TextBounds for BrandingTitle {
    const MAX_BYTES: usize = 4;
    const NAME: &'static str = "branding_title";
}

enum LongTitle {}
impl TextBounds for LongTitle {
    const MAX_BYTES: usize = 64;
    const NAME: &'static str = "branding_title";
}

enum FaviconUrl {}
impl TextBounds for FaviconUrl {
    const MAX_BYTES: usize = 512;
    const NAME: &'static str = "branding_favicon_url";
}

#[test]
fn display_settings_report_only_the_field_label_and_limit() {
    let secret = "secret-title-text";
    let error = secret.parse::<DisplayText<BrandingTitle>>().unwrap_err();
    assert_eq!(error.kind(), ValidationErrorKind::TooLong);
    assert_eq!(error.field(), "branding_title");
    assert_eq!(error.to_string(), "branding_title exceeds 4 bytes");
    assert_log_safe(&error, secret);

    let error = "sec\u{7}ret".parse::<DisplayText<LongTitle>>().unwrap_err();
    assert_eq!(error.kind(), ValidationErrorKind::ControlChar);
    assert_log_safe(&error, "sec\u{7}ret");

    for (input, kind) in [
        ("/secret path.svg", ValidationErrorKind::Whitespace),
        ("javascript:secret()", ValidationErrorKind::Malformed),
        (
            "ftp://secret.example/icon.svg",
            ValidationErrorKind::Malformed,
        ),
    ] {
        let error = input.parse::<PublicAssetUrl<FaviconUrl>>().unwrap_err();
        assert_eq!(error.kind(), kind, "{input:?}");
        assert_eq!(error.field(), "branding_favicon_url");
        assert_log_safe(&error, input);
    }
    let long = format!("/{}", "secret".repeat(2000));
    let error = long.parse::<PublicAssetUrl<FaviconUrl>>().unwrap_err();
    assert_eq!(error.kind(), ValidationErrorKind::TooLong);
    assert_eq!(error.to_string(), "branding_favicon_url exceeds 512 bytes");
}
