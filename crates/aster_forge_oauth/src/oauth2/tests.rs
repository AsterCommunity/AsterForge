use super::*;
use std::collections::HashMap;

fn client(method: ClientAuthenticationMethod) -> OAuth2Client {
    let secret =
        (method != ClientAuthenticationMethod::PublicClient).then(|| "client-secret".to_owned());
    OAuth2Client::new("client-id", secret, method).unwrap()
}

#[test]
fn pkce_matches_rfc7636_appendix_b() {
    assert_eq!(
        pkce_s256("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk").unwrap(),
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    );
    for invalid in [
        "short",
        &"a".repeat(129),
        "contains space........................................",
    ] {
        assert_eq!(pkce_s256(invalid), Err(OAuth2Error::InvalidPkceVerifier));
    }
}

#[test]
fn generated_values_are_fresh_and_verifier_stays_out_of_the_authorization_url() {
    let first = AuthorizationRequest::generate_with_nonce().unwrap();
    let second = AuthorizationRequest::generate_with_nonce().unwrap();
    assert_ne!(first.state(), second.state());
    assert_ne!(first.nonce(), second.nonce());
    assert_ne!(first.pkce_verifier(), second.pkce_verifier());

    let url = client(ClientAuthenticationMethod::PublicClient)
        .authorization_url(
            "https://issuer.example/authorize?prompt=consent",
            "myapp://callback",
            "openid email",
            &first,
        )
        .unwrap();
    let parsed = Url::parse(&url).unwrap();
    let query: HashMap<_, _> = parsed.query_pairs().into_owned().collect();
    assert_eq!(query.get("response_type").map(String::as_str), Some("code"));
    assert_eq!(query.get("state").map(String::as_str), Some(first.state()));
    assert_eq!(query.get("nonce").map(String::as_str), first.nonce());
    assert_eq!(
        query.get("code_challenge_method").map(String::as_str),
        Some("S256")
    );
    assert_eq!(
        query.get("code_challenge").map(String::as_str),
        Some(pkce_s256(first.pkce_verifier()).unwrap().as_str())
    );
    assert_eq!(query.get("prompt").map(String::as_str), Some("consent"));
    assert!(!url.contains(first.pkce_verifier()));
}

#[test]
fn basic_uses_rfc6749_form_encoding_and_stays_out_of_the_form() {
    let client = OAuth2Client::new(
        "id:+ /",
        Some("päss/+=&".to_owned()),
        ClientAuthenticationMethod::ClientSecretBasic,
    )
    .unwrap();
    let request = client
        .token_request(
            "https://issuer.example/token",
            "code",
            "https://app.example/callback",
            &"a".repeat(43),
        )
        .unwrap();
    let header = request.authorization_header().unwrap();
    let encoded = header.strip_prefix("Basic ").unwrap();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .unwrap();
    assert_eq!(
        String::from_utf8(decoded).unwrap(),
        "id%3A%2B+%2F:p%C3%A4ss%2F%2B%3D%26"
    );
    let form: HashMap<_, _> = url::form_urlencoded::parse(request.form_body().as_bytes()).collect();
    assert!(!form.contains_key("client_id"));
    assert!(!form.contains_key("client_secret"));
    assert!(form.contains_key("code_verifier"));
}

#[test]
fn post_and_public_send_exactly_their_own_authentication_shape() {
    let post = client(ClientAuthenticationMethod::ClientSecretPost)
        .token_request(
            "https://issuer.example/token",
            "code",
            "https://app.example/callback",
            &"a".repeat(43),
        )
        .unwrap();
    assert!(post.authorization_header().is_none());
    let fields: HashMap<_, _> = url::form_urlencoded::parse(post.form_body().as_bytes()).collect();
    assert_eq!(fields.get("client_id").unwrap().as_ref(), "client-id");
    assert_eq!(
        fields.get("client_secret").unwrap().as_ref(),
        "client-secret"
    );

    let public = client(ClientAuthenticationMethod::PublicClient)
        .token_request(
            "https://issuer.example/token",
            "code",
            "https://app.example/callback",
            &"a".repeat(43),
        )
        .unwrap();
    assert!(public.authorization_header().is_none());
    let fields: HashMap<_, _> =
        url::form_urlencoded::parse(public.form_body().as_bytes()).collect();
    assert_eq!(fields.get("client_id").unwrap().as_ref(), "client-id");
    assert!(!fields.contains_key("client_secret"));
}

#[test]
fn authentication_configuration_refuses_crossed_inputs_without_fallback() {
    assert_eq!(
        OAuth2Client::new(
            "client",
            Some("secret".to_owned()),
            ClientAuthenticationMethod::PublicClient
        )
        .unwrap_err(),
        OAuth2Error::SecretWithPublicClient
    );
    for method in [
        ClientAuthenticationMethod::ClientSecretBasic,
        ClientAuthenticationMethod::ClientSecretPost,
    ] {
        assert_eq!(
            OAuth2Client::new("client", None, method).unwrap_err(),
            OAuth2Error::MissingClientSecret
        );
    }
}

#[test]
fn endpoints_refuse_userinfo_and_debug_hides_queries() {
    let client = client(ClientAuthenticationMethod::PublicClient);
    let verifier = "a".repeat(43);
    assert_eq!(
        client
            .token_request(
                "https://user:password@issuer.example/token",
                "code",
                "https://app.example/callback",
                &verifier,
            )
            .unwrap_err(),
        OAuth2Error::InvalidEndpoint
    );
    let request = client
        .token_request(
            "https://issuer.example/token?api_key=canary-query",
            "code",
            "https://app.example/callback",
            &verifier,
        )
        .unwrap();
    let rendered = format!("{request:?}");
    assert!(!rendered.contains("canary-query"), "{rendered}");
    assert!(
        rendered.contains("https://issuer.example/token"),
        "{rendered}"
    );
}

#[test]
fn token_responses_are_strict_about_types_values_and_duplicates() {
    let valid = TokenResponse::parse(
        br#"{"access_token":"opaque","token_type":"bearer","id_token":"header.payload.sig","expires_in":3600}"#,
    )
    .unwrap();
    assert_eq!(valid.access_token(), "opaque");
    assert_eq!(valid.id_token(), Some("header.payload.sig"));
    assert_eq!(valid.expires_in(), Some(3600));

    for (body, expected) in [
        (r"{}", OAuth2Error::InvalidTokenResponse),
        (r#"{"access_token":" "}"#, OAuth2Error::MissingAccessToken),
        (
            r#"{"access_token":"t","token_type":"MAC"}"#,
            OAuth2Error::UnsupportedTokenType,
        ),
        (
            r#"{"access_token":"t","expires_in":"3600"}"#,
            OAuth2Error::InvalidTokenResponse,
        ),
        (
            r#"{"access_token":"t","id_token":42}"#,
            OAuth2Error::InvalidTokenResponse,
        ),
        (
            r#"{"access_token":"first","access_token":"second"}"#,
            OAuth2Error::InvalidTokenResponse,
        ),
        (
            r#"{"access_token":["not-a-string"]}"#,
            OAuth2Error::InvalidTokenResponse,
        ),
        (r#"["not-an-object"]"#, OAuth2Error::InvalidTokenResponse),
    ] {
        assert_eq!(
            TokenResponse::parse(body.as_bytes()).unwrap_err(),
            expected,
            "{body}"
        );
    }
}

#[test]
fn token_response_body_limit_is_exact() {
    const LIMIT: usize = 64 * 1024;
    let prefix = "{\"access_token\":\"";
    let suffix = "\",\"token_type\":\"Bearer\"}";
    let padding = LIMIT - prefix.len() - suffix.len();

    let mut body = String::with_capacity(LIMIT);
    body.push_str(prefix);
    body.push_str(&"a".repeat(padding));
    body.push_str(suffix);
    assert_eq!(body.len(), LIMIT);
    assert!(TokenResponse::parse(body.as_bytes()).is_ok());

    let oversized = format!("{prefix}{}{suffix}", "a".repeat(padding + 1));
    assert_eq!(oversized.len(), LIMIT + 1);
    assert_eq!(
        TokenResponse::parse(oversized.as_bytes()).unwrap_err(),
        OAuth2Error::TokenResponseTooLarge
    );
}

#[test]
fn debug_never_exposes_credentials_tokens_or_the_form() {
    let request = client(ClientAuthenticationMethod::ClientSecretBasic)
        .token_request(
            "https://issuer.example/token?api_key=canary-query",
            "authorization-code",
            "https://app.example/callback",
            &"a".repeat(43),
        )
        .unwrap();
    let response =
        TokenResponse::parse(br#"{"access_token":"secret-token","id_token":"secret-id"}"#).unwrap();
    for rendered in [format!("{request:?}"), format!("{response:?}")] {
        for secret in [
            "client-secret",
            "Basic ",
            "authorization-code",
            "secret-token",
            "secret-id",
            "canary-query",
        ] {
            assert!(!rendered.contains(secret), "{rendered}");
        }
    }
}
