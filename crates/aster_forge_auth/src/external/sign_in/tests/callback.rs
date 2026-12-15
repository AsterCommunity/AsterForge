//! The login callback: taken once, and only in the browser that started it; the one that signs
//! the account in sets the session's cookies with the proof it hands over.

use super::link::Kernel;
use super::*;
use crate::browser::{BrowserRefusal, BrowserRequest, BrowserSessions, RequestSourceMode};
use crate::cookies::{CookieHeaders, CookiePrefix};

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

/// The provider's redirect as a browser sends it: a top-level `GET` from another site
/// (`Sec-Fetch-Site: cross-site`, no `Origin`) with the cookies the browser holds; `referer` is
/// the provider's page, or none (the provider's referrer policy).
fn redirect<'a>(cookie_headers: &'a [&'a str], referer: Option<&'a str>) -> BrowserRequest<'a> {
    BrowserRequest {
        method: "GET",
        cookie_headers,
        request_origin: &REQUEST,
        origin: None,
        referer,
        sec_fetch_site: Some("cross-site"),
        csrf_token: None,
        authorization: None,
    }
}

/// A callback that signs the account in, brought back as a browser brings it: the source check
/// refuses that request in either mode, and the proof the answer carries sets the session's
/// cookies, for a created account and then through its linked identity.
pub(super) async fn a_signed_in_callback_sets_the_session_cookies(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let kernel = Kernel::at(&world, Arc::new(SystemClock)).await;
    let browser = BrowserSessions::new(
        kernel.sessions.clone(),
        r#"["https://accounts.example.test"]"#.parse().expect("origins"),
        CookiePrefix::new("aster-forge").expect("prefix"),
    );
    let cookies = cookie_header(&["browser"]);
    let cookie_headers = [cookies.as_str()];
    let referers = [
        Some("https://idp.example/oauth2/authorize?client_id=forge"),
        None,
    ];
    for (referer, how) in referers
        .into_iter()
        .zip([SignedInHow::Created, SignedInHow::Linked])
    {
        let request = redirect(&cookie_headers, referer);
        for mode in [
            RequestSourceMode::OptionalWhenPresent,
            RequestSourceMode::Required,
        ] {
            assert_eq!(
                browser.check_source(&request, mode).err(),
                Some(BrowserRefusal::UntrustedSource),
                "the provider's redirect, {referer:?}, {mode:?}"
            );
        }
        let state = start(&world, PROVIDER).await;
        let transport = browser.transport(&request);
        let callback = world
            .flows
            .begin_callback(
                &state,
                CookieHeaders::new(request.cookie_headers, transport),
            )
            .await
            .expect("callback")
            .answer
            .expect("the browser that started it");
        let answered = world
            .flows
            .finish_callback(
                callback,
                &profile("b1", Some("bea@mail.example"), Verified),
                &"callback",
            )
            .await
            .expect("finish");
        let ExternalSignIn::SignedIn {
            first_factor,
            how: signed_in_how,
            checked,
            ..
        } = answered.answer
        else {
            panic!("signed in, not {:?}", answered.answer);
        };
        assert_eq!(signed_in_how, how);
        let issued = kernel.issue(&world, &first_factor).await;
        let session = browser.issue(checked, issued).expect("cookies");
        let account = account_by(&world, "bea@mail.example").await;
        assert_eq!(session.answer.account(), account.id());
        let set: Vec<String> = session
            .cookies
            .iter()
            .map(|intent| transport.render(intent).as_str().to_owned())
            .collect();
        let value_of = |name: &str| {
            set.iter()
                .find_map(|cookie| cookie.strip_prefix(name)?.strip_prefix('='))
                .and_then(|rest| rest.split(';').next())
                .unwrap_or_else(|| panic!("{name} in {set:?}"))
                .to_owned()
        };
        let access = value_of("__Host-aster-forge-access");
        let _refresh = value_of("__Host-aster-forge-refresh");
        let _csrf = value_of("__Host-aster-forge-csrf");
        let live = kernel
            .sessions
            .live(&access)
            .await
            .expect("live read")
            .expect("the access cookie's session is live");
        assert_eq!(live.account().id(), account.id());
    }
    world.db.close().await.expect("close");
    database.cleanup().await;
}
