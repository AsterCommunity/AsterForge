//! QQ Connect `OAuth2` provider driver.
//!
//! QQ Connect uses fixed `OAuth2` endpoints plus a provider-specific openid lookup before fetching
//! user information. The driver keeps the QQ namespace scoped by client id and returns a normalized
//! profile without email claims because QQ does not provide a verified email in this flow.

use crate::flow::EmailVerification;
use aster_forge_utils::text::FreeText;
use async_trait::async_trait;
use reqwest::header;
use serde::Deserialize;

use crate::provider::{ExternalAuthProtocol, ExternalAuthProviderKind};
use crate::{
    ExternalAuthError, ExternalAuthFieldProblem, OAuth2ErrorCode, ProviderProblem, ProviderReply,
    ProviderStep, Result,
};
use crate::{
    flow::{ExternalAuthAuthorizationStart, ExternalAuthCallback, ExternalAuthProfile},
    provider::{
        ExternalAuthProviderConfig, ExternalAuthProviderDescriptor, ExternalAuthProviderDriver,
        ExternalAuthProviderTestCheck, ExternalAuthProviderTestResult,
    },
};

use super::endpoint::{ErrorReply, Replies, request_failed, rfc_problem};
use super::oauth2::{
    OAuth2ProviderDriver, oauth2_http_client, read_json, require_client_id, require_url,
    validate_url,
};

const QQ_NAMESPACE_PREFIX: &str = "qq:";
const QQ_AUTHORIZATION_URL: &str = "https://graph.qq.com/oauth2.0/authorize";
const QQ_TOKEN_URL: &str = "https://graph.qq.com/oauth2.0/token";
const QQ_OPENID_URL: &str = "https://graph.qq.com/oauth2.0/me";
const QQ_USERINFO_URL: &str = "https://graph.qq.com/user/get_user_info";
const QQ_DEFAULT_SCOPES: &str = "get_user_info";
const QQ_OPENID_MAX_LEN: usize = 255;
const QQ_SNAPSHOT_MAX_LEN: usize = 255;

/// QQ Connect `OAuth2` provider driver.
#[derive(Default)]
pub struct QqProviderDriver;

/// The `error` of a QQ reply. QQ sends a number; a string is accepted too.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum QqCode {
    Number(i64),
    Text(String),
}

impl QqCode {
    /// The code as text, or `None` for 0, which means success.
    fn into_text(self) -> Option<String> {
        let text = match self {
            Self::Number(code) => code.to_string(),
            Self::Text(code) => code,
        };
        (text.trim() != "0").then_some(text)
    }
}

/// What a QQ Connect code means.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum QqMeaning {
    /// The `OAuth2` code with the same meaning.
    Means(OAuth2ErrorCode),
    /// The application's configuration or registration is wrong, or the code is one the table
    /// ties neither to the user's grant nor to an outage.
    Configuration,
}

/// QQ Connect's table of public return codes for `OAuth2`
/// (<https://wiki.connect.qq.com/公共返回码说明>), every code it lists. Only a code the table
/// ties to the user's grant refuses the sign-in, and only one it ties to load, a rate limit or an
/// internal error is an outage; the others are the application's configuration. Matching a code
/// here also makes it the loggable [`ProviderProblem::Misconfigured`] code.
const QQ_CODES: &[(&str, QqMeaning)] = {
    use OAuth2ErrorCode::{AccessDenied, InvalidGrant, ServerError, TemporarilyUnavailable};
    use QqMeaning::{Configuration, Means};
    &[
        ("100000", Configuration),
        ("100001", Configuration),
        ("100002", Configuration),
        ("100003", Configuration),
        ("100004", Configuration),
        // The code is missing.
        ("100005", Means(InvalidGrant)),
        ("100006", Configuration),
        ("100007", Configuration),
        ("100008", Configuration),
        // The client secret (appkey) is wrong.
        ("100009", Configuration),
        // The callback address is not the registered one.
        ("100010", Configuration),
        ("100011", Configuration),
        ("100012", Configuration),
        // The access token was revoked, expired, withdrawn or not accepted.
        ("100013", Means(InvalidGrant)),
        ("100014", Means(InvalidGrant)),
        ("100015", Means(InvalidGrant)),
        ("100016", Means(InvalidGrant)),
        ("100017", Configuration),
        ("100018", Configuration),
        // "Exchanging the code for an access token failed": no subject named.
        ("100019", Configuration),
        // The code was already used.
        ("100020", Means(InvalidGrant)),
        ("100021", Configuration),
        ("100022", Configuration),
        ("100023", Configuration),
        ("100024", Configuration),
        ("100025", Configuration),
        ("100026", Configuration),
        ("100027", Configuration),
        ("100028", Configuration),
        ("100029", Configuration),
        // The user did not authorize the API, or removed the permission.
        ("100030", Means(AccessDenied)),
        ("100031", Configuration),
        // Overloaded.
        ("100032", Means(TemporarilyUnavailable)),
        ("100033", Configuration),
        ("100034", Configuration),
        // The user is not signed in.
        ("100035", Means(InvalidGrant)),
        ("100036", Configuration),
        ("100037", Configuration),
        ("100038", Configuration),
        ("100039", Configuration),
        ("100040", Configuration),
        ("100041", Configuration),
        ("100042", Configuration),
        ("100043", Configuration),
        ("100044", Configuration),
        // The user changed the password, which voided the token.
        ("100045", Means(InvalidGrant)),
        ("100046", Configuration),
        ("100048", Configuration),
        ("100049", Configuration),
        ("100050", Configuration),
        ("100051", Configuration),
        ("100052", Configuration),
        ("100053", Configuration),
        ("100054", Configuration),
        ("100055", Configuration),
        ("100056", Configuration),
        ("100057", Configuration),
        ("100058", Configuration),
        ("100059", Configuration),
        // "Sign-in forbidden": the table names neither the user nor the application.
        ("100060", Configuration),
        ("100061", Configuration),
        // The application's rate limit.
        ("100062", Means(TemporarilyUnavailable)),
        ("100063", Configuration),
        ("100065", Configuration),
        ("100066", Configuration),
        // The code expired, or is not a valid code.
        ("100067", Means(InvalidGrant)),
        ("100068", Means(InvalidGrant)),
        ("110401", Configuration),
        ("110404", Configuration),
        // Sign-in requests are limited for now.
        ("110405", Means(TemporarilyUnavailable)),
        ("110406", Configuration),
        ("110500", Configuration),
        ("110501", Configuration),
        ("110502", Configuration),
        ("110503", Configuration),
        // An internal error.
        ("110504", Means(ServerError)),
        ("110505", Configuration),
        ("110506", Configuration),
        ("110507", Configuration),
        ("110508", Configuration),
        ("110509", Configuration),
        ("110510", Configuration),
    ]
};

/// How QQ's replies read: its table first, then RFC 6749 for a text code. A 2xx error reply with
/// no code either knows is a configuration problem, like the codes the table does not tie to the
/// user or to an outage.
fn qq_problem(reply: &ErrorReply<'_>) -> ProviderProblem {
    match QQ_CODES.iter().find(|(code, _)| reply.error == Some(*code)) {
        Some((_, QqMeaning::Means(error_code))) => reply.with_code(Some(*error_code)),
        Some((code, QqMeaning::Configuration)) => reply.misconfigured(Some(*code)),
        None => {
            let problem = rfc_problem(reply);
            if matches!(
                problem,
                ProviderProblem::Refused {
                    error_code: None | Some(OAuth2ErrorCode::Other),
                }
            ) {
                reply.misconfigured(None)
            } else {
                problem
            }
        }
    }
}

/// No `Debug`: it holds the access token.
#[derive(Deserialize)]
struct QqTokenResponse {
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    error: Option<QqCode>,
    #[serde(default)]
    error_description: Option<String>,
    #[serde(default)]
    msg: Option<String>,
}

#[derive(Debug, Deserialize)]
struct QqOpenIdResponse {
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    openid: String,
    #[serde(default)]
    error: Option<QqCode>,
    #[serde(default)]
    error_description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct QqUserInfoResponse {
    ret: i64,
    #[serde(default)]
    msg: Option<String>,
    #[serde(default)]
    nickname: Option<String>,
}

impl QqProviderDriver {
    /// Creates a QQ Connect provider driver with fixed `OAuth2` endpoints.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ExternalAuthProviderDriver for QqProviderDriver {
    fn kind(&self) -> ExternalAuthProviderKind {
        ExternalAuthProviderKind::Qq
    }

    fn descriptor(&self) -> ExternalAuthProviderDescriptor {
        ExternalAuthProviderDescriptor {
            kind: ExternalAuthProviderKind::Qq,
            protocol: ExternalAuthProtocol::OAuth2,
            display_name: "QQ",
            description: "QQ Connect OAuth2 sign-in using fixed token, openid and user info endpoints.",
            default_scopes: QQ_DEFAULT_SCOPES,
            issuer_url_required: false,
            manual_endpoint_configuration_supported: false,
            authorization_url_required: false,
            token_url_required: false,
            userinfo_url_required: false,
            supports_discovery: false,
            supports_pkce: true,
            supports_email_verified_claim: false,
        }
    }

    async fn start_authorization(
        &self,
        provider: &ExternalAuthProviderConfig,
        redirect_uri: &str,
    ) -> Result<ExternalAuthAuthorizationStart> {
        OAuth2ProviderDriver::new()
            .start_authorization(&qq_oauth2_config(provider), redirect_uri)
            .await
    }

    async fn exchange_callback(
        &self,
        provider: &ExternalAuthProviderConfig,
        callback: ExternalAuthCallback,
    ) -> Result<ExternalAuthProfile> {
        let provider = qq_oauth2_config(provider);
        let pkce_verifier = callback.pkce_verifier.ok_or(ExternalAuthError::stored(
            "pkce_verifier",
            ExternalAuthFieldProblem::Missing,
        ))?;
        let http_client = oauth2_http_client(&provider)?;
        let access_token = exchange_qq_code_for_token(
            &http_client,
            &provider,
            &callback.code,
            &callback.redirect_uri,
            &pkce_verifier,
        )
        .await?;
        let openid = fetch_qq_openid(&http_client, &provider, &access_token).await?;
        let userinfo = fetch_qq_userinfo(&http_client, &provider, &access_token, &openid).await?;
        Ok(ExternalAuthProfile {
            identity_namespace: qq_identity_namespace(&provider)?,
            subject: validate_qq_openid(&openid)?,
            email: None,
            email_verification: EmailVerification::Unverified,
            display_name: normalize_optional_snapshot(userinfo.nickname),
            preferred_username: None,
            tenant: None,
            domain_owner_verified: false,
        })
    }

    async fn test_provider(
        &self,
        provider: &ExternalAuthProviderConfig,
    ) -> Result<ExternalAuthProviderTestResult> {
        require_client_id(provider)?;
        let provider = qq_oauth2_config(provider);
        let authorization_url =
            require_url(provider.authorization_url.as_deref(), "authorization_url")?;
        let token_url = require_url(provider.token_url.as_deref(), "token_url")?;
        let userinfo_url = require_url(provider.userinfo_url.as_deref(), "userinfo_url")?;
        validate_url(authorization_url, "authorization_url")?;
        validate_url(token_url, "token_url")?;
        validate_url(userinfo_url, "userinfo_url")?;
        validate_url(QQ_OPENID_URL, "openid_url")?;

        Ok(ExternalAuthProviderTestResult {
            provider: self.descriptor().display_name.to_string(),
            issuer: Some(qq_identity_namespace(&provider)?),
            authorization_endpoint: Some(authorization_url.to_string()),
            token_endpoint: Some(token_url.to_string()),
            userinfo_endpoint: Some(userinfo_url.to_string()),
            jwks_key_count: None,
            checks: vec![
                ExternalAuthProviderTestCheck {
                    name: "qq_endpoints".to_string(),
                    success: true,
                    message:
                        "QQ authorization, token, openid and userinfo endpoints are configured"
                            .to_string(),
                },
                ExternalAuthProviderTestCheck {
                    name: "qq_openid".to_string(),
                    success: true,
                    message: "QQ openid is fetched before get_user_info during sign-in".to_string(),
                },
            ],
        })
    }
}

fn qq_oauth2_config(provider: &ExternalAuthProviderConfig) -> ExternalAuthProviderConfig {
    let mut provider = provider.clone();
    provider.provider_kind = ExternalAuthProviderKind::Qq;
    provider.protocol = ExternalAuthProtocol::OAuth2;
    provider.issuer_url = Some(
        qq_identity_namespace(&provider)
            .unwrap_or_else(|_| format!("{QQ_NAMESPACE_PREFIX}{}", provider.client_id.trim())),
    );
    provider.authorization_url = Some(QQ_AUTHORIZATION_URL.to_owned());
    provider.token_url = Some(QQ_TOKEN_URL.to_owned());
    provider.userinfo_url = Some(QQ_USERINFO_URL.to_owned());
    provider.scopes = if provider.scopes.trim().is_empty() {
        QQ_DEFAULT_SCOPES.to_string()
    } else {
        provider.scopes.trim().to_string()
    };
    provider.subject_claim = Some("openid".to_string());
    provider.username_claim = None;
    provider.display_name_claim = Some("nickname".to_string());
    provider.email_claim = None;
    provider.email_verified_claim = None;
    provider.avatar_url_claim = Some("figureurl_qq_2".to_string());
    provider
}

async fn exchange_qq_code_for_token(
    http_client: &aster_forge_http::HttpClient,
    provider: &ExternalAuthProviderConfig,
    code: &str,
    redirect_uri: &str,
    pkce_verifier: &str,
) -> Result<String> {
    let result = async {
        let token_url = require_url(provider.token_url.as_deref(), "token_url")?;
        let mut token_url = validate_url(token_url, "token_url")?;
        {
            let mut query = token_url.query_pairs_mut();
            query.append_pair("grant_type", "authorization_code");
            query.append_pair("client_id", &provider.client_id);
            // The client secret travels in the URL query: QQ Connect's token endpoint takes it
            // as a query parameter, and the openid and userinfo requests below carry the access
            // token the same way. The shape is imposed by the QQ API, not chosen here. The two
            // values differ in scope: the authorization code is single-use and dies with this
            // exchange, while the client secret is a long-lived credential that a URL captured
            // by a proxy or a log can replay in later exchanges, so the code's one-time use
            // does not bound the secret's exposure. Transport errors never carry the URL
            // (`aster_forge_http` strips it when it classifies an error), and provider logs
            // carry the step classification only (`logged_step`), never a URL.
            if let Some(client_secret) = provider
                .client_secret
                .as_deref()
                .map(str::trim)
                .filter(|secret| !secret.is_empty())
            {
                query.append_pair("client_secret", client_secret);
            }
            query.append_pair("code", code);
            query.append_pair("redirect_uri", redirect_uri);
            // QQ Connect docs do not list PKCE, but authorization uses the shared
            // OAuth2 driver which sends a code_challenge, so keep the token request paired.
            query.append_pair("code_verifier", pkce_verifier);
            query.append_pair("fmt", "json");
        }
        let response = http_client
            .get(token_url)
            .header(header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|error| request_failed(ProviderStep::TokenExchange, error))?;
        let token_response = read_json::<QqTokenResponse>(
            response,
            ProviderStep::TokenExchange,
            qq_replies(provider),
        )
        .await?;
        // A non-zero code is an error even next to a token.
        let error = token_response.error.and_then(QqCode::into_text);
        if error.is_some() || token_response.access_token.trim().is_empty() {
            return Err(qq_missing(
                provider,
                ProviderStep::TokenExchange,
                "access_token",
                error.as_deref(),
                token_response
                    .error_description
                    .as_deref()
                    .or(token_response.msg.as_deref()),
            ));
        }
        Ok(token_response.access_token)
    }
    .await;
    super::logged_step(provider.provider_kind, ProviderStep::TokenExchange, result)
}

async fn fetch_qq_openid(
    http_client: &aster_forge_http::HttpClient,
    provider: &ExternalAuthProviderConfig,
    access_token: &str,
) -> Result<String> {
    let result = async {
        let mut openid_url = qq_openid_url(provider)?;
        {
            let mut query = openid_url.query_pairs_mut();
            query.append_pair("access_token", access_token);
            query.append_pair("fmt", "json");
        }
        let response = http_client
            .get(openid_url)
            .header(header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|error| request_failed(ProviderStep::OpenId, error))?;
        let openid_response =
            read_json::<QqOpenIdResponse>(response, ProviderStep::OpenId, qq_replies(provider))
                .await?;
        if !openid_response.client_id.is_empty() && openid_response.client_id != provider.client_id
        {
            return Err(ExternalAuthError::provider(
                ProviderStep::OpenId,
                ProviderProblem::ClientIdMismatch,
            ));
        }
        // A non-zero code is an error even next to an openid.
        let error = openid_response.error.and_then(QqCode::into_text);
        if error.is_some() || openid_response.openid.trim().is_empty() {
            return Err(qq_missing(
                provider,
                ProviderStep::OpenId,
                "openid",
                error.as_deref(),
                openid_response.error_description.as_deref(),
            ));
        }
        Ok(openid_response.openid)
    }
    .await;
    super::logged_step(provider.provider_kind, ProviderStep::OpenId, result)
}

async fn fetch_qq_userinfo(
    http_client: &aster_forge_http::HttpClient,
    provider: &ExternalAuthProviderConfig,
    access_token: &str,
    openid: &str,
) -> Result<QqUserInfoResponse> {
    let result = async {
        let userinfo_url = require_url(provider.userinfo_url.as_deref(), "userinfo_url")?;
        let mut userinfo_url = validate_url(userinfo_url, "userinfo_url")?;
        {
            let mut query = userinfo_url.query_pairs_mut();
            query.append_pair("access_token", access_token);
            query.append_pair("oauth_consumer_key", &provider.client_id);
            query.append_pair("openid", openid);
        }
        let response = http_client
            .get(userinfo_url)
            .header(header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|error| request_failed(ProviderStep::Userinfo, error))?;
        let userinfo =
            read_json::<QqUserInfoResponse>(response, ProviderStep::Userinfo, qq_replies(provider))
                .await?;
        if userinfo.ret != 0 {
            let code = userinfo.ret.to_string();
            return Err(qq_replies(provider)
                .failure(
                    ProviderStep::Userinfo,
                    None,
                    Some(&code),
                    userinfo.msg.as_deref(),
                    &header::HeaderMap::new(),
                )
                .into());
        }
        Ok(userinfo)
    }
    .await;
    super::logged_step(provider.provider_kind, ProviderStep::Userinfo, result)
}

fn qq_identity_namespace(provider: &ExternalAuthProviderConfig) -> Result<String> {
    let client_id = provider.client_id.trim();
    if client_id.is_empty() {
        return Err(ExternalAuthError::invalid(
            "client_id",
            ExternalAuthFieldProblem::Empty,
        ));
    }
    if client_id.chars().any(char::is_control) {
        return Err(ExternalAuthError::invalid(
            "client_id",
            ExternalAuthFieldProblem::ContainsControl,
        ));
    }
    Ok(format!("{QQ_NAMESPACE_PREFIX}{client_id}"))
}

fn qq_openid_url(provider: &ExternalAuthProviderConfig) -> Result<reqwest::Url> {
    let token_url = provider
        .token_url
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(QQ_TOKEN_URL);
    if token_url == QQ_TOKEN_URL {
        return validate_url(QQ_OPENID_URL, "openid_url");
    }
    let parsed = validate_url(token_url, "token_url")?;
    qq_openid_url_from_token_url(parsed)
}

fn qq_openid_url_from_token_url(mut token_url: reqwest::Url) -> Result<reqwest::Url> {
    {
        let mut paths = token_url.path_segments_mut().map_err(|()| {
            ExternalAuthError::invalid("token_url", ExternalAuthFieldProblem::NotHierarchical)
        })?;
        paths.pop_if_empty();
        paths.pop();
        paths.push("me");
    }
    token_url.set_query(None);
    token_url.set_fragment(None);
    Ok(token_url)
}

fn validate_qq_openid(value: &str) -> Result<String> {
    let value = value.trim();
    if value.is_empty() || value.len() > QQ_OPENID_MAX_LEN || value.chars().any(char::is_control) {
        return Err(ExternalAuthError::provider(
            ProviderStep::OpenId,
            ProviderProblem::InvalidClaim { claim: "openid" },
        ));
    }
    Ok(value.to_string())
}

fn normalize_optional_snapshot(value: Option<String>) -> Option<String> {
    value
        .map(|value| {
            value
                .chars()
                .filter(|ch| !ch.is_control())
                .collect::<String>()
        })
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(|value| FreeText::bytes(&value, QQ_SNAPSHOT_MAX_LEN).into_string())
}

/// QQ's provider configuration with its reply rules.
const fn qq_replies(provider: &ExternalAuthProviderConfig) -> Replies<'_> {
    Replies::new(provider, qq_problem)
}

/// A QQ reply with an error or without `field`: an error reply when it carries an error,
/// otherwise incomplete.
fn qq_missing(
    provider: &ExternalAuthProviderConfig,
    step: ProviderStep,
    field: &'static str,
    error: Option<&str>,
    description: Option<&str>,
) -> ExternalAuthError {
    if ProviderReply::new(error, description, None).is_empty() {
        return ExternalAuthError::provider(step, ProviderProblem::MissingField { field });
    }
    qq_replies(provider)
        .failure(step, None, error, description, &header::HeaderMap::new())
        .into()
}

#[cfg(test)]
mod reply_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn provider() -> ExternalAuthProviderConfig {
        ExternalAuthProviderConfig {
            id: 1,
            key: "qq".to_string(),
            provider_kind: ExternalAuthProviderKind::Qq,
            protocol: ExternalAuthProtocol::OAuth2,
            options: crate::provider::ExternalAuthProviderOptions::default(),
            issuer_url: Some("https://ignored.example.com".to_string()),
            authorization_url: Some("https://ignored.example.com/auth".to_string()),
            token_url: Some("https://ignored.example.com/token".to_string()),
            userinfo_url: Some("https://ignored.example.com/userinfo".to_string()),
            client_id: "100000001".to_string(),
            client_secret: Some("secret".to_string()),
            scopes: String::new(),
            subject_claim: Some("sub".to_string()),
            username_claim: Some("login".to_string()),
            display_name_claim: Some("name".to_string()),
            email_claim: Some("email".to_string()),
            email_verified_claim: Some("email_verified".to_string()),
            groups_claim: None,
            avatar_url_claim: None,
            outbound_http_user_agent: None,
            #[cfg(any(feature = "oauth2", feature = "oidc"))]
            outbound_http_client: None,
        }
    }

    #[test]
    fn qq_config_uses_fixed_endpoints_and_claim_semantics() {
        let mut provider = provider();
        provider.authorization_url = None;
        provider.token_url = None;
        provider.userinfo_url = None;
        let config = qq_oauth2_config(&provider);

        assert_eq!(config.provider_kind, ExternalAuthProviderKind::Qq);
        assert_eq!(config.protocol, ExternalAuthProtocol::OAuth2);
        assert_eq!(config.issuer_url.as_deref(), Some("qq:100000001"));
        assert_eq!(
            config.authorization_url.as_deref(),
            Some(QQ_AUTHORIZATION_URL)
        );
        assert_eq!(config.token_url.as_deref(), Some(QQ_TOKEN_URL));
        assert_eq!(config.userinfo_url.as_deref(), Some(QQ_USERINFO_URL));
        assert_eq!(config.scopes, QQ_DEFAULT_SCOPES);
        assert_eq!(config.subject_claim.as_deref(), Some("openid"));
        assert_eq!(config.username_claim, None);
        assert_eq!(config.display_name_claim.as_deref(), Some("nickname"));
        assert_eq!(config.email_claim, None);
        assert_eq!(config.email_verified_claim, None);
        assert_eq!(config.avatar_url_claim.as_deref(), Some("figureurl_qq_2"));
    }

    #[test]
    fn qq_identity_namespace_is_client_scoped() {
        let mut first = provider();
        first.client_id = "100000001".to_string();
        let mut second = provider();
        second.client_id = "200000002".to_string();

        assert_eq!(qq_identity_namespace(&first).unwrap(), "qq:100000001");
        assert_eq!(qq_identity_namespace(&second).unwrap(), "qq:200000002");
    }

    #[test]
    fn qq_openid_url_preserves_mock_path_prefix() {
        let openid_url = qq_openid_url_from_token_url(
            reqwest::Url::parse("http://127.0.0.1:3000/prefix/qq/token?fmt=json#fragment").unwrap(),
        )
        .unwrap();

        assert_eq!(openid_url.as_str(), "http://127.0.0.1:3000/prefix/qq/me");
    }

    #[test]
    fn qq_openid_validation_rejects_empty_control_and_long_values() {
        assert_eq!(validate_qq_openid(" openid-1 ").unwrap(), "openid-1");
        assert!(validate_qq_openid("").is_err());
        assert!(validate_qq_openid("open\nid").is_err());
        assert!(validate_qq_openid(&"a".repeat(QQ_OPENID_MAX_LEN + 1)).is_err());
    }
    #[test]
    fn dedicated_provider_never_preserves_untrusted_destinations() {
        let mut provider = provider();
        provider.issuer_url = Some("https://attacker.invalid/issuer".into());
        provider.authorization_url = Some("https://attacker.invalid/auth".into());
        provider.token_url = Some("https://attacker.invalid/token".into());
        provider.userinfo_url = Some("https://attacker.invalid/user".into());
        let config = qq_oauth2_config(&provider);
        assert_eq!(
            config.authorization_url.as_deref(),
            Some(QQ_AUTHORIZATION_URL)
        );
        assert_eq!(config.token_url.as_deref(), Some(QQ_TOKEN_URL));
        assert_eq!(config.userinfo_url.as_deref(), Some(QQ_USERINFO_URL));
    }
}
