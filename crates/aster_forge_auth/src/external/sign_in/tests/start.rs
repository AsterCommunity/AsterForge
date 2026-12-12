//! The cookie a started sign-in sets: Forge's own, one name per start, and the one its callback
//! is taken with.

use super::*;
use crate::cookies::{CookieHeaders, CookieTransport};
use aster_forge_external_auth::flow::ExternalAuthAuthorizationStart;

/// The driver's answer for a start with `state`.
fn started(state: &str) -> ExternalAuthAuthorizationStart {
    ExternalAuthAuthorizationStart {
        authorization_url: format!("https://id.example/authorize?state={state}"),
        state: state.to_owned(),
        nonce: None,
        pkce_verifier: None,
    }
}

/// Each start sets one cookie with every attribute Forge decides (`__Host-`, `Secure`, 70
/// minutes), named with a fresh lowercase-hex suffix, so two starts never share a name; the
/// callback is taken with that cookie as rendered.
pub(super) async fn the_started_cookie_is_forges_and_each_start_names_its_own(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let mut names = Vec::new();
    for state in ["s1", "s2"] {
        let answered = world
            .flows
            .record_start(
                PROVIDER,
                started(state),
                "https://app.example/callback",
                "/home",
            )
            .await
            .expect("started");
        let [cookie] = answered.cookies.as_slice() else {
            panic!("one cookie: {:?}", answered.cookies);
        };
        let rendered = CookieTransport::Https.render(cookie).as_str().to_owned();
        let (pair, attributes) = rendered.split_once("; ").expect("attributes");
        assert_eq!(
            attributes,
            "Max-Age=4200; Path=/; HttpOnly; SameSite=Lax; Secure"
        );
        let (name, value) = pair.split_once('=').expect("a pair");
        let suffix = name
            .strip_prefix("__Host-aster-forge-external-sign-in-")
            .expect("Forge's name");
        assert_eq!(suffix.len(), 16, "{name}");
        assert!(
            suffix
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "{name}"
        );
        assert_eq!(value.len(), 64, "a 256-bit secret");
        // The rendered cookie, carried back, takes this start's callback.
        let taken = world
            .flows
            .begin_callback(state, CookieHeaders::new(&[pair], CookieTransport::Https))
            .await
            .expect("callback")
            .answer;
        assert!(taken.is_some(), "{state}");
        names.push(name.to_owned());
    }
    assert_ne!(
        names.first(),
        names.last(),
        "each start names its own cookie"
    );
    world.db.clone().close().await.expect("close");
    database.cleanup().await;
}
