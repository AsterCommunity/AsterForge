//! Microsoft Entra ID / Microsoft Account provider driver.
//!
//! Microsoft uses OIDC with tenant-aware issuer handling. This module normalizes tenant selectors,
//! builds Microsoft discovery URLs, accepts Microsoft multi-tenant issuer templates where
//! appropriate, and validates token issuers against the configured tenant policy.

use crate::flow::EmailVerification;
use async_trait::async_trait;
use openidconnect::core::{
    CoreClient, CoreIdTokenVerifier, CoreJsonWebKeySet, CoreProviderMetadata,
};
use openidconnect::{ClientId, IssuerUrl, Nonce};

use crate::provider::{ExternalAuthProtocol, ExternalAuthProviderKind, MicrosoftTenantId};
use crate::{
    ExternalAuthError, ExternalAuthFieldProblem, ProviderFailure, ProviderProblem, ProviderStep,
    Result,
};
use crate::{
    flow::{ExternalAuthAuthorizationStart, ExternalAuthCallback, ExternalAuthProfile},
    provider::{
        ExternalAuthProviderConfig, ExternalAuthProviderDescriptor, ExternalAuthProviderDriver,
        ExternalAuthProviderTestCheck, ExternalAuthProviderTestResult,
    },
};
use aster_forge_utils::net::is_loopback_host;

use super::endpoint::{ErrorReply, read_body, request_failed, rfc_problem};
use super::oidc::{
    OidcClient, discovery_failed, exchange_code, id_token_rejected, oidc_http_client,
    profile_from_id_token, redirect_url, start_authorization_with_oidc_client,
    stored_nonce_and_verifier, stored_redirect_uri,
};

const MICROSOFT_DEFAULT_TENANT: &str = "common";
const MICROSOFT_LOGIN_HOST: &str = "login.microsoftonline.com";
const MICROSOFT_LOGIN_BASE: &str = "https://login.microsoftonline.com";
const MICROSOFT_DEFAULT_SCOPES: &str = "openid profile email";
const MICROSOFT_ACCOUNT_TENANT_ID: &str = "9188040d-6c67-4c5b-b112-36a304b66dad";
const MICROSOFT_TENANT_ID_LEN: usize = 36;
const MICROSOFT_TENANT_ID_HYPHEN_POSITIONS: [usize; 4] = [8, 13, 18, 23];

/// Dedicated Microsoft sign-in provider backed by the generic OIDC driver.
#[derive(Default)]
pub struct MicrosoftProviderDriver;

impl MicrosoftProviderDriver {
    /// Creates a Microsoft provider driver with fixed Microsoft OIDC defaults.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ExternalAuthProviderDriver for MicrosoftProviderDriver {
    fn kind(&self) -> ExternalAuthProviderKind {
        ExternalAuthProviderKind::Microsoft
    }

    fn descriptor(&self) -> ExternalAuthProviderDescriptor {
        ExternalAuthProviderDescriptor {
            kind: ExternalAuthProviderKind::Microsoft,
            protocol: ExternalAuthProtocol::Oidc,
            display_name: "Microsoft",
            description: "Microsoft Entra ID OpenID Connect sign-in with tenant-aware issuer handling.",
            default_scopes: MICROSOFT_DEFAULT_SCOPES,
            issuer_url_required: false,
            manual_endpoint_configuration_supported: false,
            authorization_url_required: false,
            token_url_required: false,
            userinfo_url_required: false,
            supports_discovery: true,
            supports_pkce: true,
            supports_email_verified_claim: false,
        }
    }

    async fn start_authorization(
        &self,
        provider: &ExternalAuthProviderConfig,
        redirect_uri: &str,
    ) -> Result<ExternalAuthAuthorizationStart> {
        let provider = microsoft_oidc_config(provider)?;
        let client = build_microsoft_client(&provider, redirect_uri).await?;
        Ok(start_authorization_with_oidc_client(&provider, &client))
    }

    async fn exchange_callback(
        &self,
        provider: &ExternalAuthProviderConfig,
        callback: ExternalAuthCallback,
    ) -> Result<ExternalAuthProfile> {
        exchange_microsoft_callback(&microsoft_oidc_config(provider)?, callback).await
    }

    async fn test_provider(
        &self,
        provider: &ExternalAuthProviderConfig,
    ) -> Result<ExternalAuthProviderTestResult> {
        test_microsoft_provider(&microsoft_oidc_config(provider)?).await
    }
}

/// Normalizes admin input into the Microsoft OIDC issuer stored on the provider.
///
/// Empty input falls back to `common`. Non-URL input is interpreted as a tenant
/// selector (`common`, `organizations`, `consumers`, or a tenant UUID), while a
/// full URL must already point at `login.microsoftonline.com/{tenant}/v2.0`.
///
/// # Errors
///
/// Returns [`ExternalAuthError`] when the Microsoft tenant or issuer input is invalid.
pub fn normalize_microsoft_tenant_or_issuer_url(value: Option<String>) -> Result<Option<String>> {
    let Some(value) = value else {
        return Ok(Some(microsoft_issuer_url_for_tenant(
            MICROSOFT_DEFAULT_TENANT,
        )));
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(Some(microsoft_issuer_url_for_tenant(
            MICROSOFT_DEFAULT_TENANT,
        )));
    }
    if starts_with_http_url(trimmed) {
        return normalize_microsoft_issuer_url(trimmed).map(Some);
    }
    let tenant = canonicalize_microsoft_tenant(trimmed)?;
    Ok(Some(microsoft_issuer_url_for_tenant(&tenant)))
}

/// Normalizes a Microsoft tenant selector from admin input.
///
/// Empty input returns the default `common` tenant. A full Microsoft issuer URL is accepted and
/// reduced to its tenant segment. The result is always lowercase for tenant aliases and tenant IDs.
///
/// # Errors
///
/// Returns [`ExternalAuthError`] when the Microsoft tenant or issuer input is invalid.
pub fn normalize_microsoft_tenant_input(value: Option<String>) -> Result<String> {
    let Some(value) = value else {
        return Ok(MICROSOFT_DEFAULT_TENANT.to_string());
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(MICROSOFT_DEFAULT_TENANT.to_string());
    }
    if starts_with_http_url(trimmed) {
        return normalize_microsoft_issuer_url(trimmed)
            .and_then(|issuer| microsoft_tenant_from_issuer_string(&issuer));
    }
    canonicalize_microsoft_tenant(trimmed)
}

/// Applies fixed Microsoft defaults before delegating to the generic OIDC driver.
///
/// Tests may still inject a loopback issuer so local mock OIDC servers can
/// exercise the callback path without pretending to be Microsoft.
fn microsoft_oidc_config(
    provider: &ExternalAuthProviderConfig,
) -> Result<ExternalAuthProviderConfig> {
    let mut provider = provider.clone();
    provider.provider_kind = ExternalAuthProviderKind::Microsoft;
    provider.protocol = ExternalAuthProtocol::Oidc;
    provider.issuer_url = Some(microsoft_effective_issuer_url(&provider)?);
    provider.authorization_url = None;
    provider.token_url = None;
    provider.userinfo_url = None;
    provider.scopes = if provider.scopes.trim().is_empty() {
        MICROSOFT_DEFAULT_SCOPES.to_string()
    } else {
        provider.scopes.trim().to_string()
    };
    provider.subject_claim = provider.subject_claim.or_else(|| Some("sub".to_string()));
    provider.display_name_claim = provider
        .display_name_claim
        .or_else(|| Some("name".to_string()));
    provider.email_claim = provider.email_claim.or_else(|| Some("email".to_string()));
    provider.email_verified_claim = None;
    provider.avatar_url_claim = None;
    Ok(provider)
}

fn microsoft_effective_issuer_url(provider: &ExternalAuthProviderConfig) -> Result<String> {
    if let Some(tenant) = provider
        .options
        .microsoft
        .as_ref()
        .map(|options| options.tenant.trim())
        .filter(|tenant| !tenant.is_empty())
    {
        let tenant = canonicalize_microsoft_tenant(tenant)?;
        return Ok(microsoft_issuer_url_for_tenant(&tenant));
    }

    let Some(issuer_url) = provider.issuer_url.as_deref() else {
        return Ok(microsoft_issuer_url_for_tenant(MICROSOFT_DEFAULT_TENANT));
    };
    let issuer_url = issuer_url.trim();
    if issuer_url.is_empty() {
        return Ok(microsoft_issuer_url_for_tenant(MICROSOFT_DEFAULT_TENANT));
    }
    if starts_with_http_url(issuer_url) {
        return normalize_microsoft_issuer_url(issuer_url);
    }
    normalize_microsoft_tenant_or_issuer_url(Some(issuer_url.to_string()))?.ok_or(
        ExternalAuthError::invalid("issuer_url", ExternalAuthFieldProblem::Empty),
    )
}

async fn exchange_microsoft_callback(
    provider: &ExternalAuthProviderConfig,
    callback: ExternalAuthCallback,
) -> Result<ExternalAuthProfile> {
    let result = async {
        let (nonce, pkce_verifier) = stored_nonce_and_verifier(&callback)?;
        // The stored redirect URI is checked as stored state before it builds the client.
        let redirect_uri = stored_redirect_uri(&callback.redirect_uri)?;
        let metadata = discover_microsoft_provider(provider).await?;
        let client =
            build_client_from_metadata(provider, &callback.redirect_uri, metadata.clone())?;
        let token_response = exchange_code(
            provider,
            &client,
            callback.code,
            pkce_verifier,
            redirect_uri,
            microsoft_problem,
        )
        .await?;

        let id_token =
            token_response
                .extra_fields()
                .id_token()
                .ok_or(ExternalAuthError::provider(
                    ProviderStep::TokenExchange,
                    ProviderProblem::MissingField { field: "id_token" },
                ))?;
        let verifier = CoreIdTokenVerifier::new_public_client(
            ClientId::new(provider.client_id.clone()),
            IssuerUrl::new(provider.require_issuer_url()?.to_string()).map_err(|error| {
                ExternalAuthError::invalid(
                    "issuer_url",
                    ExternalAuthFieldProblem::NotUrl(error.into()),
                )
            })?,
            metadata.jwks().clone(),
        )
        .require_issuer_match(false)
        // Match the generic OIDC path: accept the signing algorithms the provider's
        // discovery metadata advertises instead of openidconnect's RS256-only default.
        .set_allowed_algs(
            metadata
                .id_token_signing_alg_values_supported()
                .iter()
                .cloned(),
        );
        let nonce = Nonce::new(nonce);
        let claims = id_token
            .claims(&verifier, &nonce)
            .map_err(id_token_rejected)?;
        let mut profile = profile_from_id_token(claims)?;
        apply_microsoft_profile_overrides(&mut profile);
        validate_microsoft_token_issuer(
            provider.require_issuer_url()?,
            &profile.identity_namespace,
            ProviderStep::IdToken,
        )?;
        // `Display` of the verified token emits the signing input it was verified over
        // (openidconnect 4.1 `JsonWebToken::serialize`: `{signing_input}.{signature}`), so the
        // payload read here is the verified one. This depends on openidconnect's `Display`
        // shape: re-check it on every openidconnect upgrade (see the upgrade checklist in this
        // crate's AGENTS.md and docs page, A07-N2). If the shape changes, `verified_payload`
        // answers `None` and `tenant`/`domain_owner_verified` fail closed.
        let payload = verified_payload(&id_token.to_string());
        profile.tenant = payload
            .as_ref()
            .and_then(|payload| token_tenant(payload, &profile.identity_namespace));
        profile.domain_owner_verified = payload.as_ref().is_some_and(|payload| {
            member_with_verified_domain(payload, &profile.identity_namespace)
        });
        Ok(profile)
    }
    .await;
    super::logged_step(provider.provider_kind, ProviderStep::TokenExchange, result)
}

/// Microsoft's own token-endpoint code for a wrong registration ("Error codes for token endpoint
/// errors" in the authorization code flow reference): `invalid_resource`, a resource that "hasn't
/// been configured in the tenant". `consent_required` is not one: Microsoft's action for it is to
/// send the user back to `/authorize` to consent, so it stays a refusal of this sign-in.
const MICROSOFT_CONFIGURATION_CODES: [&str; 1] = ["invalid_resource"];

/// How Microsoft's token replies read: its configuration code, then RFC 6749.
fn microsoft_problem(reply: &ErrorReply<'_>) -> ProviderProblem {
    match MICROSOFT_CONFIGURATION_CODES
        .into_iter()
        .find(|code| reply.error == Some(*code))
    {
        Some(code) => reply.misconfigured(Some(code)),
        None => rfc_problem(reply),
    }
}

/// Applies Microsoft-specific trust overrides to the extracted profile.
///
/// Microsoft ID tokens may carry `email` and `email_verified` claims, but in multi-tenant
/// deployments (`common` / `organizations`) any Entra tenant administrator controls the
/// claims their tenant emits through claims-mapping policies. The flag therefore says
/// nothing about mailbox ownership, and products must never auto-link accounts on it. The
/// descriptor already declares `supports_email_verified_claim: false`; enforce it here so
/// the untrusted claim can never pass through.
fn apply_microsoft_profile_overrides(profile: &mut ExternalAuthProfile) {
    profile.email_verification = EmailVerification::Unverified;
}

/// The payload of a compact JWT whose signature, issuer, audience and nonce were checked; `None`
/// when it doesn't decode.
///
/// The input is `JsonWebToken`'s `Display`, which openidconnect 4.1 renders as
/// `{signing_input}.{signature}`; an upgrade that changes that rendering makes this return
/// `None` (fail closed: no trusted-tenant authority) until the caller is updated. Pin and
/// re-check it per the upgrade checklist (A07-N2).
fn verified_payload(token: &str) -> Option<serde_json::Value> {
    use base64::Engine as _;
    let payload = token.split('.').nth(1).and_then(|payload| {
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(payload)
            .ok()
    })?;
    serde_json::from_slice(&payload).ok()
}

/// The tenant that issued a verified token (`payload`): its `tid`, when it is a tenant ID equal to
/// the tenant of the token's (checked) `issuer`; `None` otherwise.
fn token_tenant(payload: &serde_json::Value, issuer: &str) -> Option<MicrosoftTenantId> {
    let tid = MicrosoftTenantId::parse(payload.get("tid")?.as_str()?)?;
    let issued_by = microsoft_tenant_from_issuer_string(issuer).ok()?;
    (issued_by == tid.as_str()).then_some(tid)
}

/// Whether a verified token (`payload`, issued by `issuer`) is its tenant's own member's, with
/// the address's domain verified by that tenant. A B2B guest is homed elsewhere: an `idp` claim
/// other than the issuer, or `acct` other than 0. The domain: Microsoft's `xms_edov` optional
/// claim (email domain owner verified), `true` only; absent or anything else fails closed.
fn member_with_verified_domain(payload: &serde_json::Value, issuer: &str) -> bool {
    let member = payload
        .get("idp")
        .is_none_or(|idp| idp.as_str() == Some(issuer))
        && payload
            .get("acct")
            .is_none_or(|acct| acct.as_i64() == Some(0));
    member && payload.get("xms_edov") == Some(&serde_json::Value::Bool(true))
}

/// The tenant a Microsoft provider's policy trusts for its authoritative domains
/// (`aster_forge_auth::external::sign_in::ProviderPolicy::trusted_tenant`, feature `external`): `tenant`, a tenant ID, when
/// `provider` is a Microsoft provider configured with that one tenant. A sign-in counts as
/// authoritative through it only when the verified token was issued by that tenant to one of its
/// members whose domain it verified ([`ExternalAuthProfile::tenant`],
/// [`ExternalAuthProfile::domain_owner_verified`]): enable the `xms_edov` optional claim in the
/// app registration, or no address counts. Call it where the product saves the provider, so a
/// wrong setting is refused there (fail fast). Where it builds the policy from its row at run
/// time, an error means the row changed outside that check: treat the tenant as untrusted
/// (`None`) and log a warning, so sign-ins go on without the authority instead of failing.
///
/// # Errors
///
/// [`ExternalAuthError::InvalidInput`] for `trusted_tenant`:
/// [`ExternalAuthFieldProblem::NotSupported`] for another provider kind,
/// [`ExternalAuthFieldProblem::NotSingleTenant`] for `common`, `organizations`, `consumers` or
/// anything but a tenant ID, and [`ExternalAuthFieldProblem::NotConfiguredTenant`] when the
/// provider is configured with another tenant or several. A provider whose own tenant setting is
/// invalid answers that error.
pub fn trusted_tenant(
    provider: &ExternalAuthProviderConfig,
    tenant: &str,
) -> Result<MicrosoftTenantId> {
    let refused = |problem| ExternalAuthError::invalid("trusted_tenant", problem);
    if provider.provider_kind != ExternalAuthProviderKind::Microsoft {
        return Err(refused(ExternalAuthFieldProblem::NotSupported));
    }
    let tenant = MicrosoftTenantId::parse(tenant.trim())
        .ok_or_else(|| refused(ExternalAuthFieldProblem::NotSingleTenant))?;
    let configured =
        microsoft_tenant_from_issuer_string(&microsoft_effective_issuer_url(provider)?)?;
    if configured != tenant.as_str() {
        return Err(refused(ExternalAuthFieldProblem::NotConfiguredTenant));
    }
    Ok(tenant)
}

impl MicrosoftTenantId {
    /// `value` as a tenant ID (a UUID, any case), lowercased; `None` for anything else, the
    /// multi-tenant aliases included.
    fn parse(value: &str) -> Option<Self> {
        is_microsoft_tenant_id(value).then(|| Self(value.to_ascii_lowercase()))
    }
}

async fn test_microsoft_provider(
    provider: &ExternalAuthProviderConfig,
) -> Result<ExternalAuthProviderTestResult> {
    let metadata = discover_microsoft_provider(provider).await?;
    let token_endpoint = metadata
        .token_endpoint()
        .ok_or(ExternalAuthError::provider(
            ProviderStep::Discovery,
            ProviderProblem::MissingField {
                field: "token_endpoint",
            },
        ))?;
    let jwks_key_count = metadata.jwks().keys().len();
    Ok(ExternalAuthProviderTestResult {
        provider: "Microsoft".to_string(),
        issuer: Some(metadata.issuer().as_str().to_string()),
        authorization_endpoint: Some(metadata.authorization_endpoint().as_str().to_string()),
        token_endpoint: Some(token_endpoint.as_str().to_string()),
        userinfo_endpoint: metadata
            .userinfo_endpoint()
            .map(|url| url.as_str().to_string()),
        jwks_key_count: Some(jwks_key_count),
        checks: vec![
            ExternalAuthProviderTestCheck {
                name: "discovery".to_string(),
                success: true,
                message: "Microsoft OIDC discovery metadata was loaded".to_string(),
            },
            ExternalAuthProviderTestCheck {
                name: "jwks".to_string(),
                success: true,
                message: format!("JWKS contains {jwks_key_count} key(s)"),
            },
        ],
    })
}

async fn build_microsoft_client(
    provider: &ExternalAuthProviderConfig,
    redirect_uri: &str,
) -> Result<OidcClient> {
    let metadata = discover_microsoft_provider(provider).await?;
    build_client_from_metadata(provider, redirect_uri, metadata)
}

fn build_client_from_metadata(
    provider: &ExternalAuthProviderConfig,
    redirect_uri: &str,
    metadata: CoreProviderMetadata,
) -> Result<OidcClient> {
    let client_secret = provider
        .client_secret
        .clone()
        .filter(|secret| !secret.is_empty())
        .map(openidconnect::ClientSecret::new);
    let redirect_uri = redirect_url(redirect_uri)?;
    Ok(CoreClient::from_provider_metadata(
        metadata,
        ClientId::new(provider.client_id.clone()),
        client_secret,
    )
    .set_redirect_uri(redirect_uri))
}

async fn discover_microsoft_provider(
    provider: &ExternalAuthProviderConfig,
) -> Result<CoreProviderMetadata> {
    let result = async {
        let configured_issuer = provider.require_issuer_url()?;
        let discovery_url = microsoft_discovery_url(configured_issuer)?;
        let http_client = oidc_http_client(provider)?;
        let response = http_client
            .http()
            .get(discovery_url.as_str())
            .send()
            .await
            .map_err(|error| request_failed(ProviderStep::Discovery, error))?;
        let status = response.status();
        if !status.is_success() {
            return Err(ExternalAuthError::provider(
                ProviderStep::Discovery,
                ProviderProblem::Status {
                    status: status.as_u16(),
                    error_code: None,
                },
            ));
        }
        let body = read_body(response, ProviderStep::Discovery).await?;
        let metadata: CoreProviderMetadata = serde_json::from_slice(&body).map_err(|error| {
            ExternalAuthError::from(
                ProviderFailure::new(ProviderStep::Discovery, ProviderProblem::InvalidResponse)
                    .with_raw(error),
            )
        })?;
        validate_microsoft_discovery_issuer(configured_issuer, metadata.issuer().as_str())?;
        let jwks = CoreJsonWebKeySet::fetch_async(metadata.jwks_uri(), &http_client)
            .await
            .map_err(|error| discovery_failed(ProviderStep::Jwks, error))?;
        Ok(metadata.set_jwks(jwks))
    }
    .await;
    super::logged_step(provider.provider_kind, ProviderStep::Discovery, result)
}

fn microsoft_discovery_url(configured_issuer: &str) -> Result<reqwest::Url> {
    let issuer = parse_issuer_url(configured_issuer)?;
    if issuer.scheme() == "https" && issuer.host_str() == Some(MICROSOFT_LOGIN_HOST) {
        let tenant = microsoft_tenant_from_issuer_url(&issuer)?;
        // A canonical tenant is a known alias or a UUID, so this URL always parses.
        return parse_issuer_url(&format!(
            "{MICROSOFT_LOGIN_BASE}/{tenant}/v2.0/.well-known/openid-configuration"
        ));
    }
    append_well_known_openid_configuration(issuer)
}

fn append_well_known_openid_configuration(mut issuer: reqwest::Url) -> Result<reqwest::Url> {
    {
        let mut paths = issuer.path_segments_mut().map_err(|()| {
            ExternalAuthError::invalid("issuer_url", ExternalAuthFieldProblem::NotHierarchical)
        })?;
        paths.pop_if_empty();
        paths.push(".well-known");
        paths.push("openid-configuration");
    }
    issuer.set_query(None);
    issuer.set_fragment(None);
    Ok(issuer)
}

fn validate_microsoft_discovery_issuer(
    configured_issuer: &str,
    discovery_issuer: &str,
) -> Result<()> {
    if configured_issuer == discovery_issuer {
        return Ok(());
    }
    let configured = parse_issuer_url(configured_issuer)?;
    if configured.scheme() == "http" && configured.host_str().is_some_and(is_loopback_host) {
        return Err(rejected_discovery_issuer(ProviderProblem::IssuerMismatch));
    }
    if configured.scheme() != "https" || configured.host_str() != Some(MICROSOFT_LOGIN_HOST) {
        return Err(rejected_discovery_issuer(ProviderProblem::UntrustedIssuer));
    }
    let configured_tenant = microsoft_tenant_from_issuer_url(&configured)?;
    if !is_microsoft_multi_tenant_alias(&configured_tenant) {
        return Err(rejected_discovery_issuer(ProviderProblem::IssuerMismatch));
    }
    // Microsoft tenant-independent metadata returns a templated issuer instead
    // of the exact configured alias, for example common -> {tenantid}.
    let expected_template = microsoft_issuer_url_for_tenant("{tenantid}");
    if discovery_issuer == expected_template {
        return Ok(());
    }
    #[expect(
        clippy::map_err_ignore,
        reason = "any refusal of the token-issuer rules is an issuer mismatch at discovery; the \
                  finer refusal is not kept"
    )]
    validate_microsoft_token_issuer(configured_issuer, discovery_issuer, ProviderStep::Discovery)
        .map_err(|_| rejected_discovery_issuer(ProviderProblem::IssuerMismatch))?;
    Ok(())
}

/// The discovery document's issuer is not the configured one.
fn rejected_discovery_issuer(problem: ProviderProblem) -> ExternalAuthError {
    ExternalAuthError::provider(ProviderStep::Discovery, problem)
}

/// Parses a configured issuer URL (or one derived from it).
fn parse_issuer_url(value: &str) -> Result<reqwest::Url> {
    reqwest::Url::parse(value).map_err(|error| {
        ExternalAuthError::invalid("issuer_url", ExternalAuthFieldProblem::NotUrl(error.into()))
    })
}

/// Builds the public Microsoft identity platform issuer for a tenant selector.
fn microsoft_issuer_url_for_tenant(tenant: &str) -> String {
    format!("{MICROSOFT_LOGIN_BASE}/{}/v2.0", tenant.trim())
}

/// Normalizes a full Microsoft issuer URL and rejects non-Microsoft hosts.
fn normalize_microsoft_issuer_url(value: &str) -> Result<String> {
    let normalized = value.trim_end_matches('/');
    let parsed = parse_issuer_url(normalized)?;
    if parsed.scheme() == "http" && parsed.host_str().is_some_and(is_loopback_host) {
        return Ok(normalized.to_string());
    }
    if parsed.scheme() != "https" || parsed.host_str() != Some(MICROSOFT_LOGIN_HOST) {
        return Err(ExternalAuthError::invalid(
            "issuer_url",
            ExternalAuthFieldProblem::NotMicrosoftHost,
        ));
    }
    if parsed.query().is_some() {
        return Err(ExternalAuthError::invalid(
            "issuer_url",
            ExternalAuthFieldProblem::HasQuery,
        ));
    }
    if parsed.fragment().is_some() {
        return Err(ExternalAuthError::invalid(
            "issuer_url",
            ExternalAuthFieldProblem::HasFragment,
        ));
    }
    let tenant = microsoft_tenant_from_issuer_url(&parsed)?;
    Ok(microsoft_issuer_url_for_tenant(&tenant))
}

/// Extracts and validates the tenant segment from a Microsoft issuer URL.
fn microsoft_tenant_from_issuer_url(parsed: &reqwest::Url) -> Result<String> {
    let not_issuer_path = || {
        ExternalAuthError::invalid(
            "issuer_url",
            ExternalAuthFieldProblem::NotMicrosoftIssuerPath,
        )
    };
    let mut segments = parsed.path_segments().ok_or_else(not_issuer_path)?;
    let (Some(tenant), Some(version), None) = (segments.next(), segments.next(), segments.next())
    else {
        return Err(not_issuer_path());
    };
    if !version.eq_ignore_ascii_case("v2.0") {
        return Err(not_issuer_path());
    }
    canonicalize_microsoft_tenant(tenant)
}

fn microsoft_tenant_from_issuer_string(value: &str) -> Result<String> {
    microsoft_tenant_from_issuer_url(&parse_issuer_url(value)?)
}

/// Validates the issuer returned by the ID token against Microsoft tenant rules.
///
/// Concrete tenant issuers must match exactly. Multi-tenant aliases such as
/// `common`, `organizations`, and `consumers` may receive tokens issued by a
/// concrete tenant under `login.microsoftonline.com`, constrained by each
/// alias' account-type semantics.
fn validate_microsoft_token_issuer(
    configured_issuer: &str,
    token_issuer: &str,
    step: ProviderStep,
) -> Result<()> {
    if configured_issuer == token_issuer {
        return Ok(());
    }
    let configured = parse_issuer_url(configured_issuer)?;
    let invalid_issuer =
        || ExternalAuthError::provider(step, ProviderProblem::InvalidClaim { claim: "issuer" });
    #[expect(
        clippy::map_err_ignore,
        reason = "the issuer is provider input: the problem classifies the refusal, and the \
                  parser's error is not kept"
    )]
    let token = reqwest::Url::parse(token_issuer).map_err(|_| invalid_issuer())?;
    if configured.scheme() == "http" && configured.host_str().is_some_and(is_loopback_host) {
        return Err(ExternalAuthError::provider(
            step,
            ProviderProblem::IssuerMismatch,
        ));
    }
    if configured.host_str() != Some(MICROSOFT_LOGIN_HOST)
        || token.host_str() != Some(MICROSOFT_LOGIN_HOST)
        || token.scheme() != "https"
    {
        return Err(ExternalAuthError::provider(
            step,
            ProviderProblem::UntrustedIssuer,
        ));
    }
    let configured_tenant = microsoft_tenant_from_issuer_url(&configured)?;
    #[expect(
        clippy::map_err_ignore,
        reason = "the issuer is provider input: the problem classifies the refusal, and the \
                  parser's error is not kept"
    )]
    let token_tenant = microsoft_tenant_from_issuer_url(&token).map_err(|_| invalid_issuer())?;
    if is_microsoft_token_tenant_allowed_for_configured_tenant(&configured_tenant, &token_tenant) {
        return Ok(());
    }
    Err(ExternalAuthError::provider(
        step,
        ProviderProblem::IssuerMismatch,
    ))
}

fn is_microsoft_token_tenant_allowed_for_configured_tenant(
    configured_tenant: &str,
    token_tenant: &str,
) -> bool {
    if !is_microsoft_tenant_id(token_tenant) {
        return false;
    }
    match configured_tenant {
        "common" => true,
        "organizations" => !token_tenant.eq_ignore_ascii_case(MICROSOFT_ACCOUNT_TENANT_ID),
        "consumers" => token_tenant.eq_ignore_ascii_case(MICROSOFT_ACCOUNT_TENANT_ID),
        _ => false,
    }
}

/// Allows Microsoft multi-tenant aliases and UUID tenant IDs.
fn validate_microsoft_tenant(tenant: &str) -> Result<()> {
    if is_microsoft_multi_tenant_alias(tenant) || is_microsoft_tenant_id(tenant) {
        return Ok(());
    }
    Err(ExternalAuthError::invalid(
        "tenant",
        ExternalAuthFieldProblem::NotMicrosoftTenant,
    ))
}

fn canonicalize_microsoft_tenant(tenant: &str) -> Result<String> {
    let tenant = tenant.trim().to_ascii_lowercase();
    validate_microsoft_tenant(&tenant)?;
    Ok(tenant)
}

fn is_microsoft_multi_tenant_alias(value: &str) -> bool {
    matches!(value, "common" | "organizations" | "consumers")
}

fn is_microsoft_tenant_id(value: &str) -> bool {
    value.len() == MICROSOFT_TENANT_ID_LEN
        && value.chars().enumerate().all(|(index, ch)| {
            if MICROSOFT_TENANT_ID_HYPHEN_POSITIONS.contains(&index) {
                ch == '-'
            } else {
                ch.is_ascii_hexdigit()
            }
        })
}

fn starts_with_http_url(value: &str) -> bool {
    value
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        || value
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
}

#[cfg(test)]
mod tests;
