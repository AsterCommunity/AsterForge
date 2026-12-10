//! GitHub OAuth App provider driver.
//!
//! GitHub sign-in mostly follows `OAuth2` authorization code flow, but email verification requires a
//! second call to the user emails API. This driver applies GitHub's fixed endpoints and maps the
//! verified primary email into the normalized external-auth profile.

use async_trait::async_trait;
use reqwest::header;
use serde::Deserialize;

use crate::provider::{ExternalAuthProtocol, ExternalAuthProviderKind};
use crate::{ExternalAuthError, ExternalAuthFieldProblem, ProviderProblem, ProviderStep, Result};
use crate::{
    flow::{ExternalAuthAuthorizationStart, ExternalAuthCallback, ExternalAuthProfile},
    provider::{
        ExternalAuthProviderConfig, ExternalAuthProviderDescriptor, ExternalAuthProviderDriver,
        ExternalAuthProviderTestCheck, ExternalAuthProviderTestResult,
    },
};

use super::endpoint::{ErrorReply, Replies, request_failed, rfc_problem};
use super::oauth2::{
    OAuth2ProviderDriver, exchange_code_for_token, fetch_userinfo, oauth2_http_client,
    profile_from_userinfo, read_json, require_client_id, require_url, validate_url,
};

const GITHUB_AUTHORIZATION_URL: &str = "https://github.com/login/oauth/authorize";
const GITHUB_TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
const GITHUB_USERINFO_URL: &str = "https://api.github.com/user";
const GITHUB_DEFAULT_SCOPES: &str = "read:user user:email";
const GITHUB_EMAIL_IGNORED_CLAIM: &str = "__asterdrive_github_email_ignored__";
const GITHUB_EMAIL_VERIFIED_IGNORED_CLAIM: &str = "__asterdrive_github_email_verified_ignored__";

/// GitHub OAuth App provider driver.
#[derive(Default)]
pub struct GitHubProviderDriver;

#[derive(Debug, Deserialize)]
struct GitHubEmail {
    email: String,
    #[serde(default)]
    primary: bool,
    #[serde(default)]
    verified: bool,
}

impl GitHubProviderDriver {
    /// Creates a GitHub provider driver with fixed GitHub OAuth endpoints.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ExternalAuthProviderDriver for GitHubProviderDriver {
    fn kind(&self) -> ExternalAuthProviderKind {
        ExternalAuthProviderKind::GitHub
    }

    fn descriptor(&self) -> ExternalAuthProviderDescriptor {
        ExternalAuthProviderDescriptor {
            kind: ExternalAuthProviderKind::GitHub,
            protocol: ExternalAuthProtocol::OAuth2,
            display_name: "GitHub",
            description: "GitHub OAuth App sign-in with verified primary email fetched from the user emails API.",
            default_scopes: GITHUB_DEFAULT_SCOPES,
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
            .start_authorization(&github_oauth2_config(provider), redirect_uri)
            .await
    }

    async fn exchange_callback(
        &self,
        provider: &ExternalAuthProviderConfig,
        callback: ExternalAuthCallback,
    ) -> Result<ExternalAuthProfile> {
        exchange_github(&github_oauth2_config(provider), callback).await
    }

    async fn test_provider(
        &self,
        provider: &ExternalAuthProviderConfig,
    ) -> Result<ExternalAuthProviderTestResult> {
        require_client_id(provider)?;
        let provider = github_oauth2_config(provider);
        let authorization_url =
            require_url(provider.authorization_url.as_deref(), "authorization_url")?;
        let token_url = require_url(provider.token_url.as_deref(), "token_url")?;
        let userinfo_url = require_url(provider.userinfo_url.as_deref(), "userinfo_url")?;
        validate_url(authorization_url, "authorization_url")?;
        validate_url(token_url, "token_url")?;
        validate_url(userinfo_url, "userinfo_url")?;

        Ok(ExternalAuthProviderTestResult {
            provider: self.descriptor().display_name.to_string(),
            issuer: provider.issuer_url.clone(),
            authorization_endpoint: Some(authorization_url.to_string()),
            token_endpoint: Some(token_url.to_string()),
            userinfo_endpoint: Some(userinfo_url.to_string()),
            jwks_key_count: None,
            checks: vec![
                ExternalAuthProviderTestCheck {
                    name: "github_endpoints".to_string(),
                    success: true,
                    message:
                        "GitHub authorization, token, user and user emails endpoints are configured"
                            .to_string(),
                },
                ExternalAuthProviderTestCheck {
                    name: "verified_primary_email".to_string(),
                    success: true,
                    message:
                        "GitHub verified primary email is read from /user/emails during sign-in"
                            .to_string(),
                },
            ],
        })
    }
}

/// GitHub's own token-endpoint codes for a wrong OAuth App setting ("Troubleshooting OAuth app
/// access token request errors"): a wrong client ID or secret, and a callback address that is not
/// the registered one. Its other two codes, `bad_verification_code` and `unverified_user_email`,
/// concern this sign-in and stay refusals.
const GITHUB_CONFIGURATION_CODES: [&str; 2] =
    ["incorrect_client_credentials", "redirect_uri_mismatch"];

/// How GitHub's replies read, at every step: its configuration codes, then its rate limits, then
/// RFC 6749. GitHub answers an exhausted primary or secondary rate limit with 403 or 429; the
/// primary one sets `x-ratelimit-remaining: 0` and the secondary one may send `retry-after`
/// ("Rate limits for the REST API"; a secondary limit also covers OAuth access token requests).
/// A 429 is already an outage by its status, so only the 403 needs the headers.
fn github_problem(reply: &ErrorReply<'_>) -> ProviderProblem {
    if let Some(code) = GITHUB_CONFIGURATION_CODES
        .into_iter()
        .find(|code| reply.error == Some(*code))
    {
        return reply.misconfigured(Some(code));
    }
    if let Some(status @ 403) = reply.status
        && (reply.headers.contains_key(header::RETRY_AFTER)
            || reply
                .headers
                .get("x-ratelimit-remaining")
                .and_then(|value| value.to_str().ok())
                .is_some_and(|remaining| remaining.trim() == "0"))
    {
        return ProviderProblem::RateLimited { status };
    }
    rfc_problem(reply)
}

/// The sign-in against `provider`, already set to GitHub's endpoints.
async fn exchange_github(
    provider: &ExternalAuthProviderConfig,
    callback: ExternalAuthCallback,
) -> Result<ExternalAuthProfile> {
    let pkce_verifier = callback.pkce_verifier.ok_or(ExternalAuthError::stored(
        "pkce_verifier",
        ExternalAuthFieldProblem::Missing,
    ))?;
    let http_client = oauth2_http_client(provider)?;
    let token = exchange_code_for_token(
        &http_client,
        provider,
        &callback.code,
        &callback.redirect_uri,
        &pkce_verifier,
        github_problem,
    )
    .await?;
    let userinfo = fetch_userinfo(&http_client, provider, &token, github_problem).await?;
    let mut profile = profile_from_userinfo(provider, &userinfo)?;
    profile.email = fetch_verified_primary_email(&http_client, provider, &token).await?;
    profile.email_verified = profile.email.is_some();
    Ok(profile)
}

/// GitHub's claim ids: its numeric `id`, only with the default subject claim, under the namespace
/// its profiles carry.
pub(super) fn claim_source(
    provider: &ExternalAuthProviderConfig,
) -> Result<Option<crate::flow::ClaimSource>> {
    let config = github_oauth2_config(provider);
    if config.subject_claim.as_deref() != Some("id") {
        return Ok(None);
    }
    Ok(Some(crate::flow::ClaimSource {
        kind: crate::flow::IdKind::GithubId,
        issuer: super::oauth2::identity_namespace(&config)?,
    }))
}

fn github_oauth2_config(provider: &ExternalAuthProviderConfig) -> ExternalAuthProviderConfig {
    let mut provider = provider.clone();
    provider.provider_kind = ExternalAuthProviderKind::GitHub;
    provider.protocol = ExternalAuthProtocol::OAuth2;
    provider.authorization_url = Some(GITHUB_AUTHORIZATION_URL.to_owned());
    provider.token_url = Some(GITHUB_TOKEN_URL.to_owned());
    provider.userinfo_url = Some(GITHUB_USERINFO_URL.to_owned());
    provider.scopes = if provider.scopes.trim().is_empty() {
        GITHUB_DEFAULT_SCOPES.to_string()
    } else {
        provider.scopes.trim().to_string()
    };
    provider.subject_claim = provider.subject_claim.or_else(|| Some("id".to_string()));
    provider.username_claim = provider
        .username_claim
        .or_else(|| Some("login".to_string()));
    provider.display_name_claim = provider
        .display_name_claim
        .or_else(|| Some("name".to_string()));
    provider.email_claim = Some(GITHUB_EMAIL_IGNORED_CLAIM.to_string());
    provider.email_verified_claim = Some(GITHUB_EMAIL_VERIFIED_IGNORED_CLAIM.to_string());
    provider
}

async fn fetch_verified_primary_email(
    http_client: &aster_forge_http::HttpClient,
    provider: &ExternalAuthProviderConfig,
    access_token: &str,
) -> Result<Option<String>> {
    let result = async {
        let emails_url = github_emails_url(provider)?;
        let response = http_client
            .get(&emails_url)
            .bearer_auth(access_token)
            .header(header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|error| request_failed(ProviderStep::Emails, error))?;
        let emails = read_json::<Vec<GitHubEmail>>(
            response,
            ProviderStep::Emails,
            Replies::new(provider, github_problem),
        )
        .await?;
        select_verified_primary_email(emails)
    }
    .await;
    super::logged_step(provider.provider_kind, ProviderStep::Emails, result)
}

fn github_emails_url(provider: &ExternalAuthProviderConfig) -> Result<String> {
    let userinfo_url = provider
        .userinfo_url
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(GITHUB_USERINFO_URL);
    let mut parsed = validate_url(userinfo_url, "userinfo_url")?;
    let path = parsed.path().trim_end_matches('/');
    parsed.set_path(&format!("{path}/emails"));
    parsed.set_query(None);
    parsed.set_fragment(None);
    Ok(parsed.to_string())
}

fn select_verified_primary_email(emails: Vec<GitHubEmail>) -> Result<Option<String>> {
    let Some(email) = emails
        .into_iter()
        .find(|email| email.primary && email.verified)
        .map(|email| email.email.trim().to_string())
        .filter(|email| !email.is_empty())
    else {
        return Ok(None);
    };
    aster_forge_validation::email::validate_email(&email).map_err(|_| {
        ExternalAuthError::provider(
            ProviderStep::Emails,
            ProviderProblem::InvalidClaim { claim: "email" },
        )
    })?;
    Ok(Some(email))
}

#[cfg(test)]
mod reply_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn provider() -> ExternalAuthProviderConfig {
        ExternalAuthProviderConfig {
            id: 1,
            key: "github".to_string(),
            provider_kind: ExternalAuthProviderKind::GitHub,
            protocol: ExternalAuthProtocol::OAuth2,
            options: crate::provider::ExternalAuthProviderOptions::default(),
            issuer_url: None,
            authorization_url: None,
            token_url: None,
            userinfo_url: None,
            client_id: "client".to_string(),
            client_secret: Some("secret".to_string()),
            scopes: String::new(),
            subject_claim: None,
            username_claim: None,
            display_name_claim: None,
            email_claim: None,
            email_verified_claim: None,
            groups_claim: None,
            avatar_url_claim: None,
            outbound_http_user_agent: None,
            #[cfg(any(feature = "oauth2", feature = "oidc"))]
            outbound_http_client: None,
        }
    }

    /// GitHub's numeric id claims, under the namespace its profiles carry; a configured subject
    /// claim (a login can be renamed and reused) can't.
    #[test]
    fn github_ids_claim_only_with_the_default_subject() {
        let source = claim_source(&provider())
            .expect("source")
            .expect("GitHub claims");
        assert_eq!(source.kind, crate::flow::IdKind::GithubId);
        let userinfo = serde_json::json!({ "id": 42, "login": "octo" });
        let profile = super::super::oauth2::profile_from_userinfo(
            &github_oauth2_config(&provider()),
            &userinfo,
        )
        .expect("profile");
        assert_eq!(profile.identity_namespace, source.issuer);
        assert_eq!(
            profile.claim_id().map(|id| (id.kind, id.id.clone())),
            Some((crate::flow::IdKind::GithubId, "42".to_owned()))
        );
        let by_login = ExternalAuthProviderConfig {
            subject_claim: Some("login".to_owned()),
            ..provider()
        };
        assert_eq!(claim_source(&by_login).expect("source"), None);
    }

    #[test]
    fn github_config_uses_fixed_defaults_and_claims() {
        let config = github_oauth2_config(&provider());

        assert_eq!(
            config.authorization_url.as_deref(),
            Some(GITHUB_AUTHORIZATION_URL)
        );
        assert_eq!(config.token_url.as_deref(), Some(GITHUB_TOKEN_URL));
        assert_eq!(config.userinfo_url.as_deref(), Some(GITHUB_USERINFO_URL));
        assert_eq!(config.scopes, GITHUB_DEFAULT_SCOPES);
        assert_eq!(config.subject_claim.as_deref(), Some("id"));
        assert_eq!(config.username_claim.as_deref(), Some("login"));
        assert_eq!(config.display_name_claim.as_deref(), Some("name"));
    }

    #[test]
    fn github_emails_url_is_derived_from_userinfo_url() {
        let mut config = github_oauth2_config(&provider());
        config.userinfo_url = Some("https://api.github.test/user?ignored=true".to_string());

        let emails_url = github_emails_url(&config).expect("emails URL should build");

        assert_eq!(emails_url, "https://api.github.test/user/emails");
    }

    #[test]
    fn verified_primary_email_selection_requires_primary_and_verified() {
        let selected = select_verified_primary_email(vec![
            GitHubEmail {
                email: "secondary@example.com".to_string(),
                primary: false,
                verified: true,
            },
            GitHubEmail {
                email: "primary-unverified@example.com".to_string(),
                primary: true,
                verified: false,
            },
            GitHubEmail {
                email: " github@example.com ".to_string(),
                primary: true,
                verified: true,
            },
        ])
        .expect("email selection should succeed");

        assert_eq!(selected.as_deref(), Some("github@example.com"));
    }

    #[test]
    fn verified_primary_email_selection_returns_none_when_missing() {
        let selected = select_verified_primary_email(vec![
            GitHubEmail {
                email: "secondary@example.com".to_string(),
                primary: false,
                verified: true,
            },
            GitHubEmail {
                email: "primary-unverified@example.com".to_string(),
                primary: true,
                verified: false,
            },
        ])
        .expect("missing verified primary email should not error");

        assert_eq!(selected, None);
    }

    #[test]
    fn verified_primary_email_selection_rejects_invalid_email() {
        let error = select_verified_primary_email(vec![GitHubEmail {
            email: "not-an-email".to_string(),
            primary: true,
            verified: true,
        }])
        .expect_err("invalid verified primary email should fail");

        assert!(
            matches!(
                &error,
                ExternalAuthError::Provider(failure)
                    if failure.step() == ProviderStep::Emails
                        && failure.problem() == ProviderProblem::InvalidClaim { claim: "email" }
            ),
            "{error:?}"
        );
        assert!(!error.to_string().contains("not-an-email"));
    }
    #[test]
    fn dedicated_provider_never_preserves_untrusted_destinations() {
        let mut provider = provider();
        provider.issuer_url = Some("https://attacker.invalid/issuer".into());
        provider.authorization_url = Some("https://attacker.invalid/auth".into());
        provider.token_url = Some("https://attacker.invalid/token".into());
        provider.userinfo_url = Some("https://attacker.invalid/user".into());
        let config = github_oauth2_config(&provider);
        assert_eq!(
            config.authorization_url.as_deref(),
            Some(GITHUB_AUTHORIZATION_URL)
        );
        assert_eq!(config.token_url.as_deref(), Some(GITHUB_TOKEN_URL));
        assert_eq!(config.userinfo_url.as_deref(), Some(GITHUB_USERINFO_URL));
    }
}
