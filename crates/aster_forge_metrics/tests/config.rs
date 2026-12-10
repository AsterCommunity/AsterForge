//! Tests for validated observability configuration assembly.

use aster_forge_config::ValidatableConfig;
use aster_forge_metrics::{MetricsIdentity, ObservabilityConfig};
use aster_forge_utils::reverse_dns::ReverseDns;

fn identity() -> MetricsIdentity {
    MetricsIdentity {
        service_name: "example".into(),
        service_version: "0.1.0".into(),
        profile_namespace: ReverseDns::new("com.astercosm.example"),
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
    let provider = config.create_provider(&identity(), None).unwrap();
    assert!(!provider.enabled());
}

#[test]
fn enabled_uncompiled_exporter_is_rejected() {
    let mut config = ObservabilityConfig::default();
    config.prometheus.enabled = true;
    if !cfg!(feature = "backend-prometheus") {
        assert!(ValidatableConfig::validate(&config).is_err());
        assert!(config.create_provider(&identity(), None).is_err());
    }

    config.prometheus.enabled = false;
    config.otlp_metrics.enabled = true;
    if !cfg!(feature = "otlp") {
        assert!(ValidatableConfig::validate(&config).is_err());
    }
}

#[test]
fn an_invalid_identity_is_refused_before_building_provider() {
    let mut config = ObservabilityConfig::default();
    config.prometheus.enabled = cfg!(feature = "backend-prometheus");
    if config.prometheus.enabled {
        let mut invalid = identity();
        invalid.role.clear();
        assert!(config.create_provider(&invalid, None).is_err());
    }
}

/// The profile namespace is a `ReverseDns`: an identity read from configuration with `a.`, `..`
/// or another invalid namespace fails to deserialize with the rule, never the value.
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
        let error = serde_json::from_value::<MetricsIdentity>(serde_json::json!({
            "service_name": "example",
            "service_version": "0.1.0",
            "profile_namespace": namespace,
            "role": "api",
            "instance_id": "boot-1",
        }))
        .expect_err(namespace);
        let text = error.to_string();
        assert!(
            text.contains("reverse-DNS identifier"),
            "{namespace:?}: {text}"
        );
        assert!(!text.contains(namespace), "{namespace:?}: {text}");
    }
    let valid: MetricsIdentity = serde_json::from_value(serde_json::json!({
        "service_name": "example",
        "service_version": "0.1.0",
        "profile_namespace": "com.astercosm.drive",
        "role": "api",
        "instance_id": "boot-1",
    }))
    .expect("a reverse-DNS namespace");
    assert_eq!(valid.profile_namespace.as_str(), "com.astercosm.drive");
    ValidatableConfig::validate(&valid).expect("valid");
}

#[test]
fn identity_validation_reports_the_invalid_field() {
    for (field, mutate) in [
        ("service_name", 0),
        ("service_version", 1),
        ("role", 3),
        ("instance_id", 4),
        ("node_mode", 5),
    ] {
        let mut invalid = identity();
        match mutate {
            0 => invalid.service_name.clear(),
            1 => invalid.service_version.clear(),
            3 => invalid.role.clear(),
            4 => invalid.instance_id.clear(),
            _ => invalid.node_mode = Some("\n".into()),
        }
        let error = ValidatableConfig::validate(&invalid).unwrap_err();
        assert!(error.to_string().contains(&format!("identity.{field}")));
        let provider_error = ObservabilityConfig {
            prometheus: aster_forge_metrics::PrometheusSettings {
                enabled: true,
                ..Default::default()
            },
            ..Default::default()
        }
        .create_provider(&invalid, None)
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

#[derive(aster_forge_config::ValidateConfig)]
struct IdentityRoot {
    identity: MetricsIdentity,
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
    let actual = config.create_provider(&identity(), None).err().unwrap();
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

/// The provider constructor reports a missing exporter feature as `FeatureNotCompiled`.
#[test]
fn a_missing_exporter_feature_is_reported_as_such() {
    let mut config = ObservabilityConfig::default();
    config.otlp_metrics.enabled = true;
    let error = config.create_provider(&identity(), None).err();
    if !cfg!(feature = "otlp") {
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
    let message = error_chain(&config.create_provider(&identity(), None).err().unwrap());
    assert!(message.contains("otlp_metrics.timeout"));
    config.otlp_metrics.timeout_seconds = 5;
    config.otlp_metrics.endpoint = "https://user:do-not-expose@collector.test/v1/metrics".into();
    let message = error_chain(&config.create_provider(&identity(), None).err().unwrap());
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

/// The product's outbound HTTP configuration reaches the OTLP exporter: an export goes through
/// the proxy the product's builder names, as an absolute-form request for the configured
/// endpoint, which is never contacted directly.
#[cfg(feature = "otlp")]
#[tokio::test]
async fn the_outbound_http_argument_configures_the_otlp_exporter() {
    use std::io::{Read, Write};

    let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
    // The proxy's first request head, or `None` when nothing reached it within five seconds.
    let seen = std::thread::spawn(move || {
        proxy.set_nonblocking(true).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut stream = loop {
            match proxy.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if std::time::Instant::now() > deadline {
                        return None;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => panic!("{error}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut head = Vec::new();
        let mut byte = [0_u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            assert_eq!(stream.read(&mut byte).unwrap(), 1);
            head.push(byte[0]);
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .unwrap();
        Some(String::from_utf8(head).unwrap())
    });

    let mut config = ObservabilityConfig::default();
    config.otlp_metrics.enabled = true;
    config.otlp_metrics.endpoint = "http://collector.invalid/v1/metrics".into();
    config.otlp_metrics.timeout_seconds = 5;
    let outbound =
        aster_forge_http::HttpClient::builder().proxy(reqwest::Proxy::all(&proxy_url).unwrap());
    let provider = config.create_provider(&identity(), Some(outbound)).unwrap();
    let recorder =
        aster_forge_metrics::InfrastructureMetricsRecorder::new(provider.clone()).unwrap();
    aster_forge_metrics::MetricsRecorder::record_http_request(
        &recorder, "GET", "https", "/", 200, 0.1,
    );
    let flushed = provider
        .force_flush(std::time::Duration::from_secs(5))
        .await;

    let head = seen.join().unwrap();
    assert!(
        head.as_deref().is_some_and(
            |head| head.starts_with("POST http://collector.invalid/v1/metrics HTTP/1.1\r\n")
        ),
        "the export went through the product's proxy: {head:?} (flush: {flushed:?})"
    );
    flushed.unwrap();
}
