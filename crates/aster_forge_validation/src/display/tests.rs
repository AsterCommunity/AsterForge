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
    assert!(is_public_asset_url("//cdn.example.com/favicon.svg"));
    assert!(!is_public_asset_url("favicon.svg"));
    // Browsers read `\` as `/`, so `/\host` is protocol-relative in disguise.
    assert!(!is_public_asset_url("/\\evil"));
    assert!(!is_public_asset_url("/\\"));
    assert!("/\\evil".parse::<PublicAssetUrl<Favicon>>().is_err());
}

/// Bidi controls and other `Cf` format characters are rejected by display texts and asset URLs,
/// like the email parser does.
#[test]
fn display_texts_and_asset_urls_reject_format_and_bidi_control_characters() {
    for c in [
        '\u{202A}',
        '\u{202B}',
        '\u{202C}',
        '\u{202D}',
        '\u{202E}',
        '\u{2066}',
        '\u{2067}',
        '\u{2068}',
        '\u{2069}',
        '\u{200B}',
        '\u{200D}',
        '\u{2060}',
        '\u{FEFF}',
        '\u{AD}',
        '\u{61C}',
        '\u{E0001}',
    ] {
        for text in [format!("title{c}text"), format!("{c}title")] {
            let error = text.parse::<DisplayText<LongTitle>>().unwrap_err();
            assert_eq!(error.kind(), ValidationErrorKind::ForbiddenChar, "{text:?}");
            assert_eq!(error.field(), "branding_title");
            assert_log_safe(&error, &text);
        }
        for url in [format!("/icon{c}.svg"), format!("/{c}icon.svg")] {
            let error = url.parse::<PublicAssetUrl<FaviconUrl>>().unwrap_err();
            assert_eq!(error.kind(), ValidationErrorKind::ForbiddenChar, "{url:?}");
            assert_eq!(error.field(), "branding_favicon_url");
            assert_log_safe(&error, &url);
        }
    }
    let error = "/icon\u{7}.svg"
        .parse::<PublicAssetUrl<FaviconUrl>>()
        .unwrap_err();
    assert_eq!(error.kind(), ValidationErrorKind::ControlChar);
    assert_log_safe(&error, "/icon\u{7}.svg");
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

/// Texts around each rule of the bounded types: trimming, the bound, control characters,
/// whitespace and the URL shapes.
const CANDIDATES: &[&str] = &[
    "",
    "Aster",
    " Aster",
    "Aster ",
    "\u{3000}Aster",
    "Aster\u{85}",
    "Aster Drive",
    "a\u{7}b",
    "a\u{9f}b",
    "a\tb",
    "a\u{202e}b",
    "/icon\u{202e}.svg",
    "/icon\u{7}.svg",
    "/\\evil",
    "\u{e9}t\u{e9}",
    "aaaaaaaaaaaaaaaaaaaa",
    "aaaaaaaaaaaaaaaaaaaaa",
    "/favicon.svg",
    "/favicon.svg?v=1",
    "/ favicon.svg",
    "https://cdn.example.com/icon.png",
    "http://cdn.example.com/icon.png",
    "javascript:alert(1)",
    "favicon.svg",
    "//cdn.example.com/icon.png",
];

/// Whether `from_static` takes `text`, run outside a constant, where a refusal panics.
fn takes<T>(from_static: fn(&'static str) -> T, text: &'static str) -> bool {
    std::panic::catch_unwind(|| from_static(text)).is_ok()
}

/// `from_static` takes exactly the texts the type stores unchanged, and stores them as given
/// (URLs under a bound that admits the absolute ones, so both shapes are compared).
#[test]
fn from_static_takes_exactly_what_parsing_stores_unchanged() {
    let urls_taken = CANDIDATES
        .iter()
        .filter(|text| takes(PublicAssetUrl::<Favicon>::from_static, text))
        .count();
    // "", the two paths, the two absolute URLs and the protocol-relative one.
    assert_eq!(urls_taken, 6);
    for &text in CANDIDATES {
        let parsed = text.parse::<DisplayText<Title>>();
        let unchanged = parsed.as_ref().is_ok_and(|value| value.as_str() == text);
        assert_eq!(
            takes(DisplayText::<Title>::from_static, text),
            unchanged,
            "{text:?}"
        );
        if unchanged {
            assert_eq!(DisplayText::<Title>::from_static(text), parsed.unwrap());
        }

        let parsed = text.parse::<PublicAssetUrl<Favicon>>();
        let unchanged = parsed.as_ref().is_ok_and(|value| value.as_str() == text);
        assert_eq!(
            takes(PublicAssetUrl::<Favicon>::from_static, text),
            unchanged,
            "{text:?}"
        );
        if unchanged {
            assert_eq!(
                PublicAssetUrl::<Favicon>::from_static(text),
                parsed.unwrap()
            );
        }
    }
}

#[test]
fn from_static_builds_constants() {
    const TITLE: DisplayText<Title> = DisplayText::from_static("Aster");
    const EMPTY: DisplayText<Title> = DisplayText::from_static("");
    const FAVICON: PublicAssetUrl<Favicon> = PublicAssetUrl::from_static("/favicon.svg");
    const NO_FAVICON: PublicAssetUrl<Favicon> = PublicAssetUrl::from_static("");
    assert_eq!(TITLE.to_string(), "Aster");
    assert_eq!(EMPTY, DisplayText::default());
    assert_eq!(FAVICON.as_str(), "/favicon.svg");
    assert_eq!(NO_FAVICON, PublicAssetUrl::default());
}
