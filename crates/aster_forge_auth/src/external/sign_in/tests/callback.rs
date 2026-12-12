//! The login callback: taken once, and only in the browser that started it.

use super::*;
use crate::cookies::CookieHeaders;

/// A callback is taken once, and only in a browser that started it.
pub(super) async fn a_callback_is_taken_once_in_its_browser(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let state = crate::external::sign_in::start::random_token();
    let flows = world.flows.stores.flows.clone();
    let state_hash = StateHash::of(&state);
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        flows
            .insert_login_in(
                &auth.advance::<Flow>(),
                NewLoginFlow {
                    state: &state_hash,
                    binding: &BrowserBinding::of("browser"),
                    provider: PROVIDER,
                    nonce: None,
                    pkce_verifier: None,
                    redirect_uri: "https://app.example/callback",
                    return_path: "/",
                },
                FlowLifetime::from_secs(crate::external::sign_in::start::LOGIN_FLOW_SECS)
                    .expect("lifetime"),
            )
            .await
    })
    .await
    .expect("login flow");
    let take = |proofs: &'static [&'static str]| {
        let flows = world.flows.clone();
        let state = state.clone();
        async move {
            let answered = flows
                .begin_callback(
                    &state,
                    CookieHeaders::new(
                        &[cookie_header(proofs).as_str()],
                        crate::cookies::tests::https(),
                    ),
                )
                .await
                .expect("callback");
            // Another browser, or the flow spent and nothing live left: only the latter clears.
            answered.answer.is_some()
        }
    };
    assert!(!take(&["another browser"]).await);
    assert!(take(&["browser"]).await);
    assert!(!take(&["browser"]).await, "once");
    world.db.close().await.expect("close");
    database.cleanup().await;
}
