//! Tests for validated observability configuration assembly.

use aster_forge_config::ValidatableConfig;
use aster_forge_metrics::{
    MetricsIdentity, MetricsProvider, ObservabilityConfig, ObservabilityConfigSource,
};

fn identity() -> MetricsIdentity {
    MetricsIdentity {
        service_name: "example".into(),
        service_version: "0.1.0".into(),
        profile_namespace: "com.astercosm.example".into(),
        role: "api".into(),
        node_mode: None,
        instance_id: "boot-1".into(),
    }
}

#[test]
fn disabled_exporters_do_not_require_deployment_identity() {
    let config = ObservabilityConfig::default();
    assert_eq!(config.environment, "production");
    assert!(ValidatableConfig::validate(&config).is_ok());
    let provider = config.create_provider(identity()).unwrap();
    assert!(!provider.enabled());
}

#[test]
fn enabled_uncompiled_exporter_is_rejected() {
    let mut config = ObservabilityConfig::default();
    config.prometheus.enabled = true;
    if !cfg!(feature = "backend-prometheus") {
        assert!(ValidatableConfig::validate(&config).is_err());
        assert!(config.create_provider(identity()).is_err());
    }

    config.prometheus.enabled = false;
    config.otlp_metrics.enabled = true;
    if !cfg!(feature = "otlp") {
        assert!(ValidatableConfig::validate(&config).is_err());
    }
}

#[test]
fn source_constructor_rejects_invalid_identity_before_building_provider() {
    let mut config = ObservabilityConfig::default();
    config.prometheus.enabled = cfg!(feature = "backend-prometheus");
    if config.prometheus.enabled {
        let mut invalid = identity();
        invalid.profile_namespace = "aster".into();
        let source = TestSource {
            config,
            identity: invalid,
        };
        assert!(MetricsProvider::create_from_source(&source).is_err());
    }
}

/// The profile namespace is a reverse-DNS identifier: `a.` and `..` (accepted by the earlier
/// "contains a dot" check) are rejected with the rule, never the value.
#[test]
fn profile_namespace_must_be_a_reverse_dns_identifier() {
    for namespace in [
        "a.",
        "..",
        ".com.astercosm",
        "com..astercosm",
        "aster",
        "Com.astercosm.drive",
        "com.astercosm.drive-",
        "com.astercosm.dr ive",
    ] {
        let mut invalid = identity();
        invalid.profile_namespace = namespace.into();
        let error = ValidatableConfig::validate(&invalid).unwrap_err();
        let aster_forge_config::ConfigCoreError::InvalidSection {
            section: "observability.identity.profile_namespace",
            source,
        } = &error
        else {
            panic!("{namespace:?}: {error:?}");
        };
        let rule = source
            .downcast_ref::<aster_forge_utils::reverse_dns::ReverseDnsError>()
            .unwrap_or_else(|| panic!("{namespace:?}: the rule is the source"));
        for text in [error.to_string(), rule.to_string(), format!("{error:?}")] {
            assert!(!text.contains(namespace), "{namespace:?}: {text}");
        }
    }
    // The provider path keeps the rule from the source chain, still without the value.
    #[cfg(feature = "backend-prometheus")]
    {
        let mut config = ObservabilityConfig::default();
        config.prometheus.enabled = true;
        let mut invalid = identity();
        invalid.profile_namespace = "Com.secret".into();
        let Err(error) = config.create_provider(invalid) else {
            panic!("an invalid namespace must be refused");
        };
        // The typed chain: metrics error → config section error → the reverse-DNS rule.
        let mut chain = vec![error.to_string()];
        let mut cause = std::error::Error::source(&error);
        while let Some(link) = cause {
            chain.push(link.to_string());
            cause = link.source();
        }
        assert!(
            chain
                .iter()
                .any(|text| text.contains("reverse-DNS identifier")),
            "{chain:?}"
        );
        for text in chain.iter().chain([&format!("{error:?}")]) {
            assert!(!text.contains("secret"), "{text}");
        }
    }
    let mut valid = identity();
    valid.profile_namespace = "com.astercosm.drive".into();
    ValidatableConfig::validate(&valid).expect("a reverse-DNS namespace");
}

#[test]
fn identity_validation_reports_the_invalid_field() {
    for (field, mutate) in [
        ("service_name", 0),
        ("service_version", 1),
        ("profile_namespace", 2),
        ("role", 3),
        ("instance_id", 4),
        ("node_mode", 5),
    ] {
        let mut invalid = identity();
        match mutate {
            0 => invalid.service_name.clear(),
            1 => invalid.service_version.clear(),
            2 => invalid.profile_namespace.clear(),
            3 => invalid.role.clear(),
            4 => invalid.instance_id.clear(),
            _ => invalid.node_mode = Some("\n".into()),
        }
        let error = ValidatableConfig::validate(&invalid).unwrap_err();
        assert!(error.to_string().contains(&format!("identity.{field}")));
        let provider_error = MetricsProvider::create_from_source(&TestSource {
            config: ObservabilityConfig {
                prometheus: aster_forge_metrics::PrometheusSettings {
                    enabled: true,
                    ..Default::default()
                },
                ..Default::default()
            },
            identity: invalid.clone(),
        })
        .err()
        .unwrap();
        if cfg!(feature = "backend-prometheus") {
            assert!(error_chain(&provider_error).contains(&format!("identity.{field}")));
        }
        let loader_error = aster_forge_config::load_config(|| {
            Ok::<_, std::convert::Infallible>(IdentityRoot { identity: invalid })
        })
        .err()
        .unwrap();
        assert!(
            loader_error
                .to_string()
                .contains(&format!("identity.{field}"))
        );
    }
}

struct TestSource {
    config: ObservabilityConfig,
    identity: MetricsIdentity,
}

impl ObservabilityConfigSource for TestSource {
    fn validate(&self) -> aster_forge_metrics::MetricResult<()> {
        ValidatableConfig::validate(&self.config)
            .map_err(|error| aster_forge_metrics::MetricError::Config(std::sync::Arc::new(error)))
    }

    fn environment(&self) -> &str {
        &self.config.environment
    }

    fn prometheus(&self) -> Option<aster_forge_metrics::PrometheusSettings> {
        Some(self.config.prometheus.clone())
    }

    fn otlp_metrics(&self) -> Option<aster_forge_metrics::OtlpMetricsSettings> {
        Some(self.config.otlp_metrics.clone())
    }

    fn identity(&self) -> MetricsIdentity {
        self.identity.clone()
    }
}

#[derive(aster_forge_config::ValidateConfig)]
struct IdentityRoot {
    identity: MetricsIdentity,
}
impl ValidatableConfig for IdentityRoot {
    fn validate(&self) -> aster_forge_config::Result<()> {
        Ok(())
    }
}

#[test]
fn provider_preserves_section_diagnostics() {
    let config = ObservabilityConfig {
        environment: "\n".into(),
        prometheus: aster_forge_metrics::PrometheusSettings {
            enabled: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let expected = config.validate().unwrap_err().to_string();
    let actual = config.create_provider(identity()).err().unwrap();
    if cfg!(feature = "backend-prometheus") {
        assert_eq!(actual.to_string(), "the metrics configuration is invalid");
        assert!(error_chain(&actual).contains(&expected));
        assert!(expected.contains("observability.environment"));
    } else {
        // The missing feature is reported as such, before the configuration's own validation.
        assert!(
            matches!(
                actual,
                aster_forge_metrics::MetricError::InvalidConfiguration {
                    field: "observability.prometheus",
                    problem: aster_forge_metrics::MetricConfigProblem::FeatureNotCompiled {
                        feature: "backend-prometheus"
                    },
                }
            ),
            "{actual:?}"
        );
    }
}

/// Both public entry points report a missing exporter feature as `FeatureNotCompiled`.
#[test]
fn a_missing_exporter_feature_is_reported_as_such() {
    let mut config = ObservabilityConfig::default();
    config.otlp_metrics.enabled = true;
    let from_config = config.create_provider(identity()).err();
    let from_source = MetricsProvider::create_from_source(&TestSource {
        config: config.clone(),
        identity: identity(),
    })
    .err();
    for error in [from_config, from_source] {
        if cfg!(feature = "otlp") {
            continue;
        }
        let error = error.expect("OTLP without its feature is refused");
        assert!(
            matches!(
                error,
                aster_forge_metrics::MetricError::InvalidConfiguration {
                    field: "observability.otlp_metrics",
                    problem: aster_forge_metrics::MetricConfigProblem::FeatureNotCompiled {
                        feature: "otlp"
                    },
                }
            ),
            "{error:?}"
        );
    }
}

#[test]
fn identity_valid_boundaries_preserve_optional_node_mode_semantics() {
    for node_mode in [None, Some(String::new()), Some("n".repeat(128))] {
        let mut valid = identity();
        valid.node_mode = node_mode;
        assert!(valid.validate().is_ok());
    }
    let mut invalid = identity();
    invalid.service_name = "s".repeat(129);
    assert!(
        invalid
            .validate()
            .unwrap_err()
            .to_string()
            .contains("identity.service_name")
    );
}

#[cfg(feature = "otlp")]
#[test]
fn otlp_configuration_retains_field_diagnostics_without_secret_values() {
    let mut config = ObservabilityConfig::default();
    config.otlp_metrics.enabled = true;
    config.otlp_metrics.timeout_seconds = 0;
    let message = error_chain(&config.create_provider(identity()).err().unwrap());
    assert!(message.contains("otlp_metrics.timeout"));
    config.otlp_metrics.timeout_seconds = 5;
    config.otlp_metrics.endpoint = "https://user:do-not-expose@collector.test/v1/metrics".into();
    let message = error_chain(&config.create_provider(identity()).err().unwrap());
    assert!(message.contains("otlp_metrics.endpoint"));
    assert!(!message.contains("do-not-expose"));
}

#[test]
fn enabled_basic_auth_requires_the_prometheus_endpoint_whatever_else_is_enabled() {
    let auth = aster_forge_metrics::MetricsBasicAuthConfig {
        enabled: true,
        username: "prometheus".into(),
        password_hash: "unchecked-before-the-endpoint-rule".into(),
    };
    for otlp in [false, true] {
        let mut config = ObservabilityConfig::default();
        config.prometheus.basic_auth = Some(auth.clone());
        config.otlp_metrics.enabled = otlp && cfg!(feature = "otlp");
        let error = ValidatableConfig::validate(&config).unwrap_err();
        assert_eq!(
            error.to_string(),
            "observability.prometheus.basic_auth requires observability.prometheus.enabled"
        );
    }

    // A disabled section is inert without the endpoint.
    let mut config = ObservabilityConfig::default();
    config.prometheus.basic_auth = Some(aster_forge_metrics::MetricsBasicAuthConfig {
        enabled: false,
        ..auth
    });
    assert!(ValidatableConfig::validate(&config).is_ok());
}

/// `Display` of an error and each of its sources, as a log line renders the chain.
fn error_chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(error) = source {
        text.push_str(": ");
        text.push_str(&error.to_string());
        source = error.source();
    }
    text
}
