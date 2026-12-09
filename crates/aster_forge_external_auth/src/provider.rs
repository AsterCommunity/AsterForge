//! Providers: their kinds, protocols and options, the driver trait a provider implements, the
//! registry of drivers a product uses, and the normalization of provider settings. The built-in
//! drivers are in `providers`.

mod driver;
mod kind;
pub mod normalize;
mod registry;

pub use driver::{
    ExternalAuthProviderConfig, ExternalAuthProviderDescriptor, ExternalAuthProviderDriver,
    ExternalAuthProviderTestCheck, ExternalAuthProviderTestResult,
};
pub use kind::{
    EXTERNAL_AUTH_TYPE_STORAGE_LEN, ExternalAuthProtocol, ExternalAuthProviderKind,
    ExternalAuthProviderOptions, MicrosoftExternalAuthProviderOptions,
    parse_external_auth_provider_options, serialize_external_auth_provider_options,
};
#[cfg(all(test, any(feature = "oauth2", feature = "oidc")))]
pub(crate) use registry::tests_for_transport_config;
pub use registry::{ExternalAuthProviderRegistry, default_registry};
