//! The cookie a started sign-in sets: Forge's own, one name per start, and the one its callback
//! is taken with. Through the real `start_login`, with the generic `OAuth2` driver (which builds
//! the authorization URL without the network).

use super::*;
use crate::cookies::CookieHeaders;
use aster_forge_external_auth::provider::oauth2::OAuth2ProviderDriver;
use aster_forge_external_auth::provider::{ExternalAuthProtocol, ExternalAuthProviderConfig};

/// The test provider, as a product configures it.
fn provider() -> ExternalAuthProviderConfig {
    ExternalAuthProviderConfig {
        id: PROVIDER.get(),
        key: "generic".to_owned(),
        provider_kind: ExternalAuthProviderKind::GenericOAuth2,
        protocol: ExternalAuthProtocol::OAuth2,
        options: aster_forge_external_auth::provider::ExternalAuthProviderOptions::default(),
        issuer_url: None,
        authorization_url: Some("https://id.example/oauth/authorize".to_owned()),
        token_url: Some("https://id.example/oauth/token".to_owned()),
        userinfo_url: Some("https://id.example/oauth/userinfo".to_owned()),
        client_id: "client".to_owned(),
        client_secret: None,
        scopes: "profile".to_owned(),
        subject_claim: None,
        username_claim: None,
        display_name_claim: None,
        email_claim: None,
        email_verified_claim: None,
        groups_claim: None,
        avatar_url_claim: None,
        outbound_http_user_agent: None,
        outbound_http_client: None,
    }
}

/// The `state` the driver put into `authorization_url`.
fn state_of(authorization_url: &str) -> String {
    let (_, query) = authorization_url.split_once('?').expect("a query");
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix("state="))
        .expect("a state")
        .to_owned()
}

/// Each start sets one cookie with every attribute Forge decides (`__Host-`, `Secure`, 70
/// minutes), named with a fresh lowercase-hex suffix, so two starts never share a name; the
/// callback is taken with that cookie as rendered.
pub(super) async fn the_started_cookie_is_forges_and_each_start_names_its_own(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let mut names = Vec::new();
    for _ in 0..2 {
        let answered = world
            .flows
            .start_login(
                &provider(),
                &OAuth2ProviderDriver::new(),
                "https://app.example/callback",
                "/home",
            )
            .await
            .expect("started");
        let [cookie] = answered.cookies.as_slice() else {
            panic!("one cookie: {:?}", answered.cookies);
        };
        let rendered = crate::cookies::tests::https()
            .render(cookie)
            .as_str()
            .to_owned();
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
        let state = state_of(&answered.answer.authorization_url);
        let taken = world
            .flows
            .begin_callback(
                &state,
                CookieHeaders::new(&[pair], crate::cookies::tests::https()),
            )
            .await
            .expect("callback");
        assert!(taken.answer.is_some());
        assert!(
            taken.cookies.is_empty(),
            "taking the callback clears nothing yet"
        );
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

/// `Debug` of the flows and their stores names the parts and nothing they hold, for hooks without
/// `Debug` (#708): a product type holding them derives it.
pub(super) async fn debug_shows_no_state(backend: Backend) {
    #[derive(Debug)]
    #[expect(dead_code, reason = "a product type its derived `Debug` reads")]
    struct Kernel {
        stores: ExternalStores,
        flows: ExternalFlows<Product>,
    }
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let kernel = Kernel {
        stores: world.flows.stores.clone(),
        flows: world.flows.clone(),
    };
    let stores = "ExternalStores { identities: ExternalIdentityStore { .. }, \
                  flows: ExternalAuthFlowStore { .. } }";
    assert_eq!(
        format!("{kernel:?}"),
        format!(
            "Kernel {{ stores: {stores}, flows: ExternalFlows {{ stores: {stores}, \
             accounts: AccountFlows {{ .. }}, .. }} }}"
        )
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}
