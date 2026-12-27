//! What the product's provider row says, as the external flows read it under its lock.

use aster_forge_validation::email::NormalizedEmail;

use aster_forge_external_auth::flow::{Authority, Evidence, ExternalAuthProfile};
use aster_forge_external_auth::provider::{ExternalAuthProviderKind, MicrosoftTenantId};

/// Whether the instance can send mail, for the sign-in that needs the mail step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MailAvailability {
    /// A mail sender is configured: the mail step mails its link.
    Available,
    /// No mail sender is configured: a sign-in that needs the mail step is refused before a
    /// pending flow is stored, and the mail step mails nothing.
    Unavailable,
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
    /// Whether the instance takes new accounts at all; closed, no sign-in creates one, and a
    /// sign-in that would need the mail step is refused before a pending flow is stored.
    pub registration_open: bool,
    /// Whether the instance can send mail: without it, a sign-in that would need the mail step
    /// is refused before a pending flow is stored, and the mail step mails nothing.
    pub mail: MailAvailability,
    /// The address domains it may sign in with (lowercase); `None` for any. A sign-in reporting an
    /// address outside them is refused, a linked identity's too; one reporting none is not (m9).
    pub allowed_domains: Option<Vec<String>>,
    /// The address domains it is authoritative for (lowercase): a verified address there, or any
    /// from the trusted tenant, is proven.
    pub authoritative_domains: Vec<String>,
    /// The Microsoft Entra tenant trusted for the authoritative domains, which vouches for those
    /// addresses without a verified flag (Microsoft sends none): only from
    /// `provider::microsoft::trusted_tenant`, which refuses another kind, a multi-tenant alias
    /// and a tenant the provider isn't configured with. A sign-in counts only when its verified
    /// token was issued by this tenant ([`ExternalAuthProfile::tenant`]) to one of its own
    /// members whose address's domain the tenant verified
    /// ([`ExternalAuthProfile::domain_owner_verified`], the `xms_edov` optional claim, which the
    /// product enables in the app registration): an address another directory asserts, a B2B
    /// guest's included, never does (nOAuth, O45).
    pub trusted_tenant: Option<MicrosoftTenantId>,
}

impl ProviderPolicy {
    /// Whether `email` may sign in through the provider (its domain list).
    pub(crate) fn admits(&self, email: &NormalizedEmail) -> bool {
        self.allowed_domains
            .as_ref()
            .is_none_or(|domains| domains.iter().any(|domain| domain == domain_of(email)))
    }

    /// How much `profile`'s claims vouch for `email` (the address they report), with what this
    /// row says about addresses.
    pub(crate) fn evidence(
        &self,
        profile: &ExternalAuthProfile,
        email: &NormalizedEmail,
    ) -> Evidence {
        profile.evidence(
            Authority {
                kind: self.kind,
                authoritative_domains: &self.authoritative_domains,
                trusted_tenant: self.trusted_tenant.as_ref(),
            },
            email.as_str(),
        )
    }
}

/// The domain of a normalized address (after its last `@`).
fn domain_of(email: &NormalizedEmail) -> &str {
    email
        .as_str()
        .rsplit_once('@')
        .map_or("", |(_, domain)| domain)
}
