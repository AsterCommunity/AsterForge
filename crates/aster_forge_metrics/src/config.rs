//! Shared observability configuration and validated provider assembly.

use std::collections::BTreeMap;

use aster_forge_config::{
    ConfigCoreError, ConfigSettingProblem, Result as ConfigResult, ValidatableConfig,
};
use aster_forge_utils::reverse_dns::ReverseDns;
use serde::{Deserialize, Serialize};

#[cfg(feature = "otlp")]
use crate::OtlpMetricsConfig;
use crate::{MetricConfigProblem, MetricError, MetricResult, MetricsProvider, MetricsResource};

/// Product identity attached to the metrics resource and profile.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MetricsIdentity {
    /// Stable service name.
    pub service_name: String,
    /// Service build version.
    pub service_version: String,
    /// The product's reverse-DNS namespace (`com.astercosm.drive`), the profile's
    /// `service.namespace`. Deserializing validates it.
    pub profile_namespace: ReverseDns,
    /// Process role.
    pub role: String,
    /// Optional product node mode.
    #[serde(default)]
    pub node_mode: Option<String>,
    /// Stable process instance ID.
    pub instance_id: String,
}

/// Prometheus exporter settings.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct PrometheusSettings {
    /// Enables the pull reader when the crate feature is compiled.
    pub enabled: bool,
    /// Optional product-owned HTTP authentication settings.
    pub basic_auth: Option<MetricsBasicAuthConfig>,
}

/// Product-neutral Prometheus basic-auth material.
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct MetricsBasicAuthConfig {
    /// Whether the route requires authentication.
    pub enabled: bool,
    /// HTTP Basic username.
    pub username: String,
    /// Argon2id PHC password hash.
    pub password_hash: String,
}

impl std::fmt::Debug for MetricsBasicAuthConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MetricsBasicAuthConfig")
            .field("enabled", &self.enabled)
            .field("username", &"[REDACTED]")
            .field("password_hash", &"[REDACTED]")
            .finish()
    }
}

/// OTLP metrics exporter settings.
#[derive(Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct OtlpMetricsSettings {
    /// Enables the push reader when the crate feature is compiled.
    pub enabled: bool,
    /// Full OTLP metrics endpoint.
    pub endpoint: String,
    /// Static export headers.
    pub headers: BTreeMap<String, String>,
    /// Export interval in seconds.
    pub interval_seconds: u64,
    /// Request timeout in seconds.
    pub timeout_seconds: u64,
}

impl Default for OtlpMetricsSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: "http://127.0.0.1:4318/v1/metrics".into(),
            headers: BTreeMap::new(),
            interval_seconds: 60,
            timeout_seconds: 5,
        }
    }
}

impl std::fmt::Debug for OtlpMetricsSettings {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OtlpMetricsSettings")
            .field("enabled", &self.enabled)
            .field("endpoint", &"[REDACTED]")
            .field("headers", &"[REDACTED]")
            .field("interval_seconds", &self.interval_seconds)
            .field("timeout_seconds", &self.timeout_seconds)
            .finish()
    }
}

/// Product-neutral observability configuration section.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ObservabilityConfig {
    /// Deployment environment.
    pub environment: String,
    /// Prometheus settings.
    pub prometheus: PrometheusSettings,
    /// OTLP metrics settings.
    pub otlp_metrics: OtlpMetricsSettings,
}

impl Default for ObservabilityConfig {
    fn default() -> Self {
        Self {
            environment: "production".into(),
            prometheus: PrometheusSettings::default(),
            otlp_metrics: OtlpMetricsSettings::default(),
        }
    }
}

/// The outbound HTTP configuration [`ObservabilityConfig::create_provider`] gives the OTLP
/// exporter: with the `otlp` feature, an
/// [`aster_forge_http::HttpClientBuilder`](https://docs.rs/aster_forge_http) (proxy, trust roots,
/// user agent; see [`OtlpMetricsConfig::outbound_http`](crate::OtlpMetricsConfig::outbound_http)).
/// Without `otlp` it has no values, so the argument is always `None`: one call compiles with and
/// without the exporter.
#[cfg(feature = "otlp")]
pub type OtlpOutboundHttp = aster_forge_http::HttpClientBuilder;

/// The outbound HTTP configuration [`ObservabilityConfig::create_provider`] gives the OTLP
/// exporter. This build has no `otlp` feature, so the type has no values and the argument is
/// always `None`; with `otlp` it is `aster_forge_http::HttpClientBuilder`.
#[cfg(not(feature = "otlp"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OtlpOutboundHttp {}

/// The most bytes of `observability.environment` and each identity field.
const IDENTITY_MAX_BYTES: usize = 128;
/// The Prometheus endpoint's basic-auth setting.
const BASIC_AUTH: &str = "observability.prometheus.basic_auth";

const fn invalid(field: &'static str, problem: ConfigSettingProblem) -> ConfigCoreError {
    ConfigCoreError::InvalidSetting { field, problem }
}

impl ValidatableConfig for ObservabilityConfig {
    fn validate(&self) -> ConfigResult<()> {
        if self.prometheus.enabled && !cfg!(feature = "backend-prometheus") {
            return Err(invalid(
                "observability.prometheus.enabled",
                ConfigSettingProblem::FeatureNotCompiled {
                    feature: "backend-prometheus",
                },
            ));
        }
        if self.otlp_metrics.enabled && !cfg!(feature = "otlp") {
            return Err(invalid(
                "observability.otlp_metrics.enabled",
                ConfigSettingProblem::FeatureNotCompiled { feature: "otlp" },
            ));
        }
        let prometheus_enabled = self.prometheus.enabled && cfg!(feature = "backend-prometheus");
        let otlp_enabled = self.otlp_metrics.enabled && cfg!(feature = "otlp");
        if self
            .prometheus
            .basic_auth
            .as_ref()
            .is_some_and(|auth| auth.enabled)
            && !self.prometheus.enabled
        {
            return Err(invalid(
                BASIC_AUTH,
                ConfigSettingProblem::Requires {
                    setting: "observability.prometheus.enabled",
                },
            ));
        }
        if !prometheus_enabled && !otlp_enabled {
            return Ok(());
        }
        if self.environment.trim().is_empty()
            || self.environment.len() > IDENTITY_MAX_BYTES
            || self.environment.chars().any(char::is_control)
        {
            return Err(invalid(
                "observability.environment",
                ConfigSettingProblem::InvalidText {
                    max_bytes: IDENTITY_MAX_BYTES,
                },
            ));
        }
        if let Some(auth) = self
            .prometheus
            .basic_auth
            .as_ref()
            .filter(|auth| auth.enabled)
        {
            #[cfg(feature = "basic-auth")]
            validate_basic_auth(auth)?;
            #[cfg(not(feature = "basic-auth"))]
            {
                let _ = auth;
                return Err(invalid(
                    BASIC_AUTH,
                    ConfigSettingProblem::FeatureNotCompiled {
                        feature: "basic-auth",
                    },
                ));
            }
        }
        #[cfg(feature = "otlp")]
        if otlp_enabled {
            let transport = self.otlp_transport(None);
            transport.validate().map_err(|error| {
                ConfigCoreError::invalid_section("observability.otlp_metrics", error)
            })?;
        }
        Ok(())
    }
}

impl ValidatableConfig for MetricsIdentity {
    fn validate(&self) -> ConfigResult<()> {
        validate_identity(self)
    }
}

impl ObservabilityConfig {
    /// Builds the process's metrics provider: the one constructor. It validates the whole
    /// section first (an exporter this build lacks, the identity, the OTLP endpoint), then builds
    /// the enabled exporters; with none enabled the provider is disabled and needs no identity.
    ///
    /// `otlp_outbound_http` is the product's outbound HTTP configuration for the OTLP exporter,
    /// configured once like the client it gives external authentication (proxy, trust roots,
    /// user agent). `None` connects directly with the TLS backend compiled into
    /// `aster_forge_http`. Without the `otlp` feature it is always `None`.
    ///
    /// A product that records the shared infrastructure instruments wraps the provider in
    /// [`InfrastructureMetricsRecorder::new`](crate::InfrastructureMetricsRecorder::new), or
    /// composes it with its own instruments.
    ///
    /// # Errors
    /// A missing exporter feature, a refused setting or identity, or an exporter that fails to
    /// initialize.
    pub fn create_provider(
        &self,
        identity: &MetricsIdentity,
        otlp_outbound_http: Option<OtlpOutboundHttp>,
    ) -> MetricResult<MetricsProvider> {
        // A missing feature is checked first: the configuration's own validation refuses the same
        // settings with a less specific error.
        if self.prometheus.enabled && !cfg!(feature = "backend-prometheus") {
            return Err(MetricError::config(
                "observability.prometheus",
                MetricConfigProblem::FeatureNotCompiled {
                    feature: "backend-prometheus",
                },
            ));
        }
        if self.otlp_metrics.enabled && !cfg!(feature = "otlp") {
            return Err(MetricError::config(
                "observability.otlp_metrics",
                MetricConfigProblem::FeatureNotCompiled { feature: "otlp" },
            ));
        }
        ValidatableConfig::validate(self).map_err(config_error)?;
        if !self.prometheus.enabled && !self.otlp_metrics.enabled {
            return MetricsProvider::builder().build();
        }
        validate_identity(identity).map_err(config_error)?;
        let builder = MetricsProvider::builder().with_resource(MetricsResource {
            service_name: identity.service_name.clone(),
            service_version: identity.service_version.clone(),
            environment: self.environment.clone(),
            node_mode: identity.node_mode.clone().unwrap_or_default(),
            role: identity.role.clone(),
            instance_id: identity.instance_id.clone(),
        })?;
        #[cfg(feature = "backend-prometheus")]
        let builder = if self.prometheus.enabled {
            builder.with_prometheus()?
        } else {
            builder
        };
        #[cfg(feature = "otlp")]
        let builder = if self.otlp_metrics.enabled {
            builder
                .with_otlp(self.otlp_transport(otlp_outbound_http))?
                .0
        } else {
            builder
        };
        #[cfg(not(feature = "otlp"))]
        if let Some(never) = otlp_outbound_http {
            match never {}
        }
        builder
            .with_profile(&identity.profile_namespace, crate::METRICS_PROFILE_VERSION)?
            .build()
    }

    #[cfg(feature = "otlp")]
    fn otlp_transport(&self, outbound_http: Option<OtlpOutboundHttp>) -> OtlpMetricsConfig {
        OtlpMetricsConfig {
            endpoint: self.otlp_metrics.endpoint.clone(),
            headers: self.otlp_metrics.headers.clone(),
            timeout: std::time::Duration::from_secs(self.otlp_metrics.timeout_seconds),
            interval: std::time::Duration::from_secs(self.otlp_metrics.interval_seconds),
            max_request_bytes: 16 * 1024 * 1024,
            max_response_bytes: 64 * 1024,
            outbound_http,
        }
    }
}

/// The configuration's own validation refused it; its error is the source.
fn config_error(error: ConfigCoreError) -> MetricError {
    MetricError::Config(std::sync::Arc::new(error))
}

fn validate_identity(identity: &MetricsIdentity) -> ConfigResult<()> {
    for (field, value) in [
        (
            "observability.identity.service_name",
            &identity.service_name,
        ),
        (
            "observability.identity.service_version",
            &identity.service_version,
        ),
        ("observability.identity.role", &identity.role),
        ("observability.identity.instance_id", &identity.instance_id),
    ]
    .into_iter()
    .chain(
        identity
            .node_mode
            .as_ref()
            .filter(|value| !value.is_empty())
            .map(|value| ("observability.identity.node_mode", value)),
    ) {
        if value.is_empty()
            || value.len() > IDENTITY_MAX_BYTES
            || value.chars().any(char::is_control)
        {
            return Err(invalid(
                field,
                ConfigSettingProblem::InvalidText {
                    max_bytes: IDENTITY_MAX_BYTES,
                },
            ));
        }
    }
    Ok(())
}

#[cfg(feature = "basic-auth")]
fn validate_basic_auth(config: &MetricsBasicAuthConfig) -> ConfigResult<()> {
    if config.username.trim().is_empty()
        || config.username.contains(':')
        || config.username.chars().any(char::is_control)
        || config.username.len() > 256
        || config.password_hash.len() > 1024
    {
        return Err(invalid(BASIC_AUTH, ConfigSettingProblem::Invalid));
    }
    #[expect(
        clippy::map_err_ignore,
        reason = "the password hash is a secret: its setting and problem are the whole report"
    )]
    aster_forge_crypto::validate_password_hash(
        &config.password_hash,
        aster_forge_crypto::PasswordHashVerificationLimits::default(),
    )
    .map_err(|_| invalid(BASIC_AUTH, ConfigSettingProblem::Invalid))?;
    Ok(())
}
