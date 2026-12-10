//! What the product's provider row says, as the external flows read it under its lock, and how
//! much a sign-in's claims vouch for an address.

use aster_forge_validation::email::NormalizedEmail;

use crate::flow::ExternalAuthProfile;
use crate::provider::ExternalAuthProviderKind;

/// How the product's provider row is locked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderLock {
    /// A sign-in: concurrent sign-ins don't wait for each other.
    Shared,
    /// Preparing an account (K9): a first sign-in waits for it, and the other way round.
    Exclusive,
}

/// When a first sign-in through the provider creates an account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountCreation {
    /// At the first sign-in, when the provider vouches for the address.
    Immediate,
    /// After the address is confirmed by mail (K8).
    AfterMailConfirmation,
}

/// The product's provider row, as [`super::ExternalHooks::lock_provider_in`] read it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderPolicy {
    /// Whether sign-ins through it are on.
    pub enabled: bool,
    /// Its name as the product labels it, for the mails that name it.
    pub display_name: String,
    /// Its kind: Microsoft and QQ never count as verifying an address.
    pub kind: ExternalAuthProviderKind,
    /// When a first sign-in creates an account.
    pub account_creation: AccountCreation,
    /// Whether the instance takes new accounts at all; closed, no sign-in creates one.
    pub registration_open: bool,
    /// The address domains it may sign in with (lowercase); `None` for any. A sign-in reporting an
    /// address outside them is refused, a linked identity's too; one reporting none is not (m9).
    pub allowed_domains: Option<Vec<String>>,
    /// The address domains it is authoritative for (lowercase): a verified address there, or any
    /// from a trusted single-tenant directory, is proven.
    pub authoritative_domains: Vec<String>,
    /// Whether it is a single-tenant directory trusted for its authoritative domains (Microsoft
    /// Entra ID with one tenant): it vouches for those addresses without a verified flag.
    pub trusted_tenant: bool,
    /// The kind and issuer of the ids it reports for claiming prepared accounts:
    /// [`crate::provider::claim_source`] of its configuration (`None`: it can't claim).
    pub claims: Option<crate::flow::ClaimSource>,
}

/// How much a sign-in's claims vouch for the address they report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Evidence {
    /// The provider is authoritative for the address's domain.
    Authoritative,
    /// The provider reports it verified.
    Verified,
    /// Neither, or no address.
    None,
}

impl ProviderPolicy {
    /// Whether `email` may sign in through the provider (its domain list).
    pub(crate) fn admits(&self, email: &NormalizedEmail) -> bool {
        self.allowed_domains
            .as_ref()
            .is_none_or(|domains| domains.iter().any(|domain| domain == domain_of(email)))
    }

    /// How much `profile`'s claims vouch for `email` (the address they report).
    pub(crate) fn evidence(
        &self,
        profile: &ExternalAuthProfile,
        email: &NormalizedEmail,
    ) -> Evidence {
        let reports_verified = profile.email_verified
            && !matches!(
                self.kind,
                ExternalAuthProviderKind::Microsoft | ExternalAuthProviderKind::Qq
            );
        let authoritative_domain = self
            .authoritative_domains
            .iter()
            .any(|domain| domain == domain_of(email));
        if authoritative_domain && (reports_verified || self.trusted_tenant) {
            Evidence::Authoritative
        } else if reports_verified {
            Evidence::Verified
        } else {
            Evidence::None
        }
    }
}

/// The domain of a normalized address (after its last `@`).
fn domain_of(email: &NormalizedEmail) -> &str {
    email
        .as_str()
        .rsplit_once('@')
        .map_or("", |(_, domain)| domain)
}
