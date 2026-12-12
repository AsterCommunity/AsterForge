use aster_forge_utils::url::{PublicSiteOrigins, RequestOrigin};

use super::{LinkPage, link_url};
use crate::verification::LinkSecret;

fn secret() -> LinkSecret {
    LinkSecret::parse(&"A".repeat(43)).expect("a secret")
}

/// The URL is the origin, the page, then the secret (and the pending id) in the fragment only.
#[test]
fn the_secret_is_in_the_fragment() {
    let origins: PublicSiteOrigins =
        r#"["https://Accounts.Example.test/"]"#.parse().expect("origins");
    let origin = origins
        .for_request(RequestOrigin::new("https", "accounts.example.test"))
        .expect("origin");
    let page = LinkPage::new("/auth/reset");
    let token = "A".repeat(43);
    assert_eq!(
        link_url(&origin, page, &secret(), None),
        format!("https://accounts.example.test/auth/reset#token={token}")
    );
    assert_eq!(
        link_url(&origin, page, &secret(), Some("p1")),
        format!("https://accounts.example.test/auth/reset#token={token}&pending=p1")
    );
}

/// A page is a path: one leading `/`, RFC 3986 path characters only, no query, no fragment of
/// its own and no escape.
#[test]
fn a_page_is_a_path() {
    for refused in [
        "",
        "reset",
        "//evil.example",
        "/a b",
        "/reset?x",
        "/reset#x",
        "/é",
        "/a%2Fb",
        "/a\\b",
        "/a\"b",
        "/<b>",
    ] {
        assert!(
            std::panic::catch_unwind(|| LinkPage::new(refused)).is_err(),
            "{refused:?}"
        );
    }
    let _ = LinkPage::new("/");
    let _ = LinkPage::new("/auth/reset-password");
    let _ = LinkPage::new("/app/~user/a.b_c-d!$&'()*+,;=:@");
}
