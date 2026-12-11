//! How much a sign-in's claims vouch for the address they report (D5, R10, O45): the protocol's
//! part of the judgement, from the profile a driver built and what the product's provider row
//! says about addresses.

use super::{EmailVerification, ExternalAuthProfile};
use crate::provider::{ExternalAuthProviderKind, MicrosoftTenantId};

/// How much a sign-in's claims vouch for the address they report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Evidence {
    /// The provider is authoritative for the address's domain.
    Authoritative,
    /// The provider reports it verified.
    Verified,
    /// Neither, or no address.
    None,
}

/// What a product's provider row says about the addresses its sign-ins report.
#[derive(Clone, Copy, Debug)]
pub struct Authority<'a> {
    /// The provider's kind: Microsoft and QQ never count as verifying an address.
    pub kind: ExternalAuthProviderKind,
    /// The address domains it is authoritative for (lowercase): a verified address there, or
    /// one the trusted tenant vouches for, is authoritative.
    pub authoritative_domains: &'a [String],
    /// The Microsoft Entra tenant trusted for the authoritative domains: only from
    /// [`crate::provider::microsoft::trusted_tenant`] (feature `microsoft`), which refuses another
    /// kind, a multi-tenant alias and a tenant the provider isn't configured with. A sign-in
    /// counts only when its verified token was issued by this tenant
    /// ([`ExternalAuthProfile::tenant`]) to one of its own members whose address's domain the
    /// tenant verified ([`ExternalAuthProfile::domain_owner_verified`], the `xms_edov` optional
    /// claim, which the product enables in the app registration): an address another directory
    /// asserts, a B2B guest's included, never does (nOAuth, O45).
    pub trusted_tenant: Option<&'a MicrosoftTenantId>,
}

impl ExternalAuthProfile {
    /// How much these claims vouch for `email`, the address they report (normalized: lowercase,
    /// its domain after the last `@`), through a provider with `authority`.
    #[must_use]
    pub fn evidence(&self, authority: Authority<'_>, email: &str) -> Evidence {
        let reports_verified = self.email_verification == EmailVerification::Verified
            && !matches!(
                authority.kind,
                ExternalAuthProviderKind::Microsoft | ExternalAuthProviderKind::Qq
            );
        let domain = email.rsplit_once('@').map_or("", |(_, domain)| domain);
        let authoritative_domain = authority
            .authoritative_domains
            .iter()
            .any(|authoritative| authoritative == domain);
        let from_trusted_tenant = authority.kind == ExternalAuthProviderKind::Microsoft
            && authority
                .trusted_tenant
                .is_some_and(|tenant| self.tenant() == Some(tenant))
            && self.domain_owner_verified();
        if authoritative_domain && (reports_verified || from_trusted_tenant) {
            Evidence::Authoritative
        } else if reports_verified {
            Evidence::Verified
        } else {
            Evidence::None
        }
    }
}

#[cfg(test)]
mod tests;
