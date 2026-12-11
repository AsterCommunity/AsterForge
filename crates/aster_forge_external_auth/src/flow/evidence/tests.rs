//! How much a sign-in's claims vouch for an address (D5, R10, O45).

use super::*;
use crate::flow::EmailVerification;

const TENANT_ID: &str = "11111111-2222-3333-4444-555555555555";
const OTHER_TENANT_ID: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

/// The test provider's row: `kind`, authoritative for `corp.example`, trusting `tenant`.
struct Policy {
    kind: ExternalAuthProviderKind,
    authoritative_domains: Vec<String>,
    trusted_tenant: Option<MicrosoftTenantId>,
}

impl Policy {
    fn evidence(&self, profile: &ExternalAuthProfile, email: &str) -> Evidence {
        profile.evidence(
            Authority {
                kind: self.kind,
                authoritative_domains: &self.authoritative_domains,
                trusted_tenant: self.trusted_tenant.as_ref(),
            },
            email,
        )
    }
}

fn policy(kind: ExternalAuthProviderKind) -> Policy {
    Policy {
        kind,
        authoritative_domains: vec!["corp.example".to_owned()],
        trusted_tenant: None,
    }
}

fn profile(verification: EmailVerification, tenant: Option<&str>) -> ExternalAuthProfile {
    member(verification, tenant, Edov::Verified)
}

/// The `xms_edov` claim of a tenant's member: the tenant verified the address's domain, or not.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Edov {
    Verified,
    Absent,
}

/// A profile from `tenant`, its domain verified by the tenant (`xms_edov` of a member) or not.
fn member(
    verification: EmailVerification,
    tenant: Option<&str>,
    edov: Edov,
) -> ExternalAuthProfile {
    let mut profile = ExternalAuthProfile::new(
        format!("https://login.microsoftonline.com/{TENANT_ID}/v2.0"),
        "subject".to_owned(),
    );
    profile.email_verification = verification;
    profile.tenant = tenant.map(|tenant| MicrosoftTenantId(tenant.to_owned()));
    profile.domain_owner_verified = edov == Edov::Verified;
    profile
}

fn email(address: &str) -> &str {
    address
}

/// A provider that reports the address verified: authoritative in its domains, verified
/// elsewhere; Microsoft and QQ never count as reporting it.
#[test]
fn a_verified_flag_counts_only_where_it_means_something() {
    let corp = email("ann@corp.example");
    let mail = email("ann@mail.example");
    let oidc = policy(ExternalAuthProviderKind::Oidc);
    assert_eq!(
        oidc.evidence(&profile(EmailVerification::Verified, None), corp),
        Evidence::Authoritative
    );
    assert_eq!(
        oidc.evidence(&profile(EmailVerification::Verified, None), mail),
        Evidence::Verified
    );
    assert_eq!(
        oidc.evidence(&profile(EmailVerification::Unverified, None), corp),
        Evidence::None
    );
    for kind in [
        ExternalAuthProviderKind::Microsoft,
        ExternalAuthProviderKind::Qq,
    ] {
        let policy = policy(kind);
        assert_eq!(
            policy.evidence(&profile(EmailVerification::Verified, None), corp),
            Evidence::None,
            "{kind:?}"
        );
        assert_eq!(
            policy.evidence(&profile(EmailVerification::Verified, None), mail),
            Evidence::None,
            "{kind:?}"
        );
    }
}

/// A trusted tenant vouches for its authoritative domains only in a token it issued (nOAuth):
/// another tenant's token, a token without a tenant, an address outside the domains, and another
/// provider kind never count.
#[test]
fn a_trusted_tenant_vouches_only_for_its_own_tokens() {
    let corp = email("ann@corp.example");
    let mut microsoft = policy(ExternalAuthProviderKind::Microsoft);
    microsoft.trusted_tenant = Some(MicrosoftTenantId(TENANT_ID.to_owned()));
    assert_eq!(
        microsoft.evidence(
            &profile(EmailVerification::Unverified, Some(TENANT_ID)),
            corp
        ),
        Evidence::Authoritative
    );
    assert_eq!(
        microsoft.evidence(
            &profile(EmailVerification::Unverified, Some(OTHER_TENANT_ID)),
            corp
        ),
        Evidence::None,
        "another tenant's token"
    );
    assert_eq!(
        microsoft.evidence(&profile(EmailVerification::Unverified, None), corp),
        Evidence::None,
        "no tenant"
    );
    assert_eq!(
        microsoft.evidence(
            &member(EmailVerification::Unverified, Some(TENANT_ID), Edov::Absent),
            corp
        ),
        Evidence::None,
        "the tenant's token for a guest, or without xms_edov"
    );
    assert_eq!(
        microsoft.evidence(
            &profile(EmailVerification::Unverified, Some(TENANT_ID)),
            email("ann@mail.example")
        ),
        Evidence::None,
        "outside the authoritative domains"
    );
    let mut qq = Policy {
        kind: microsoft.kind,
        authoritative_domains: microsoft.authoritative_domains.clone(),
        trusted_tenant: microsoft.trusted_tenant.clone(),
    };
    qq.kind = ExternalAuthProviderKind::Qq;
    assert_eq!(
        qq.evidence(&profile(EmailVerification::Verified, Some(TENANT_ID)), corp),
        Evidence::None,
        "QQ never vouches"
    );
}
