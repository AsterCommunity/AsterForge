//! Explicit OTLP HTTP/protobuf transport. SDK environment variables never take precedence.

use crate::{MetricConfigProblem, MetricError, MetricResult, MetricsProviderBuilder};
use opentelemetry_proto::tonic::collector::metrics::v1::{
    ExportMetricsServiceRequest, ExportMetricsServiceResponse,
};
use opentelemetry_sdk::{
    error::{OTelSdkError, OTelSdkResult},
    metrics::{PeriodicReader, Temporality, data::ResourceMetrics, exporter::PushMetricExporter},
};
use prost::Message;
use std::{
    collections::BTreeMap,
    fmt,
    io::Read,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

/// Credentials and endpoint are deliberately omitted from Debug and errors.
#[derive(Clone)]
pub struct OtlpMetricsConfig {
    /// Full signal endpoint, e.g. `https://collector.example/v1/metrics`.
    pub endpoint: String,
    /// Static HTTP headers attached to every export request (at most 16, never logged).
    pub headers: BTreeMap<String, String>,
    /// Per-request deadline; must be positive, at most one minute, and not exceed `interval`.
    pub timeout: Duration,
    /// Push cadence; between one second and one hour.
    pub interval: Duration,
    /// Upper bound for one encoded export request body (at most 64 MiB).
    pub max_request_bytes: usize,
    /// Upper bound accepted for one export response body (at most 1 MiB).
    pub max_response_bytes: usize,
    /// The product's outbound HTTP configuration (TLS backend, proxy, trust roots, user agent),
    /// configured once like the client it passes to external authentication.
    ///
    /// The exporter overrides only its deadlines: `timeout` and `connect_timeout` are both set to
    /// [`Self::timeout`]. The proxy, trust roots, user agent and pool settings are
    /// kept as given. The exporter's client is a blocking client, which has no idle-read timer or
    /// async observer, so the builder's `read_timeout` and `observer` do not apply to it.
    ///
    /// `None` uses Forge's default: direct connections (no proxy). The TLS backend is the one the
    /// product compiled into `aster_forge_http` (this crate never chooses one); without any, an
    /// `https` endpoint fails validation with [`MetricError::Tls`], at startup.
    pub outbound_http: Option<aster_forge_http::HttpClientBuilder>,
}

impl fmt::Debug for OtlpMetricsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OtlpMetricsConfig")
            .field("endpoint", &"[REDACTED]")
            .field("headers", &"[REDACTED]")
            .field("timeout", &self.timeout)
            .field("interval", &self.interval)
            .field(
                "outbound_http",
                &self
                    .outbound_http
                    .as_ref()
                    .map(aster_forge_http::HttpClientBuilder::settings),
            )
            .finish_non_exhaustive()
    }
}

impl OtlpMetricsConfig {
    /// # Errors
    /// Returns a redacted error for invalid endpoints, headers, timeouts or size limits, and
    /// [`MetricError::Tls`] for an `https` endpoint when `aster_forge_http` has no TLS backend.
    pub fn validate(&self) -> MetricResult<()> {
        const ENDPOINT: &str = "observability.otlp_metrics.endpoint";
        let url = reqwest::Url::parse(&self.endpoint)
            .map_err(|_| MetricError::config(ENDPOINT, MetricConfigProblem::NotUrl))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(MetricError::config(
                ENDPOINT,
                MetricConfigProblem::NotHttpScheme,
            ));
        }
        if url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(MetricError::config(
                ENDPOINT,
                MetricConfigProblem::NotPlainEndpoint,
            ));
        }
        if self.timeout.is_zero()
            || self.timeout > Duration::from_mins(1)
            || self.timeout > self.interval
        {
            return Err(MetricError::config(
                "observability.otlp_metrics.timeout",
                MetricConfigProblem::InvalidTimeout,
            ));
        }
        if self.interval < Duration::from_secs(1) || self.interval > Duration::from_hours(1) {
            return Err(MetricError::config(
                "observability.otlp_metrics.interval",
                MetricConfigProblem::IntervalOutOfRange,
            ));
        }
        if self.headers.len() > 16 {
            return Err(MetricError::config(
                "observability.otlp_metrics.headers",
                MetricConfigProblem::TooMany { max: 16 },
            ));
        }
        if self.max_request_bytes == 0 || self.max_request_bytes > 64 * 1024 * 1024 {
            return Err(MetricError::config(
                "observability.otlp_metrics.max_request_bytes",
                MetricConfigProblem::OutOfRange {
                    min: 1,
                    max: 64 * 1024 * 1024,
                },
            ));
        }
        if self.max_response_bytes == 0 || self.max_response_bytes > 1024 * 1024 {
            return Err(MetricError::config(
                "observability.otlp_metrics.max_response_bytes",
                MetricConfigProblem::OutOfRange {
                    min: 1,
                    max: 1024 * 1024,
                },
            ));
        }
        for (key, value) in &self.headers {
            let name = reqwest::header::HeaderName::from_bytes(key.as_bytes()).map_err(|_| {
                MetricError::config(
                    "observability.otlp_metrics.headers",
                    MetricConfigProblem::InvalidHeaderName,
                )
            })?;
            if matches!(
                name.as_str(),
                "content-type" | "content-length" | "host" | "connection" | "transfer-encoding"
            ) || value.len() > 4096
                || reqwest::header::HeaderValue::from_str(value).is_err()
            {
                return Err(MetricError::config(
                    "observability.otlp_metrics.headers",
                    MetricConfigProblem::InvalidHeader,
                ));
            }
        }
        if url.scheme() == "https" {
            aster_forge_http::require_tls("an https:// OTLP metrics endpoint")
                .map_err(MetricError::Tls)?;
        }
        Ok(())
    }
}

/// This snapshot is local and remains readable when the push destination fails.
#[derive(Clone, Default)]
pub struct OtlpExportDiagnostics {
    inner: Arc<Diagnostics>,
}
#[derive(Default)]
struct Diagnostics {
    successes: AtomicU64,
    failures: AtomicU64,
    last_success_unix_seconds: AtomicU64,
}

/// Point-in-time copy of the OTLP push counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OtlpExportSnapshot {
    /// Completed export attempts since provider startup.
    pub successes: u64,
    /// Failed export attempts since provider startup.
    pub failures: u64,
    /// Unix timestamp (seconds) of the last successful export; zero before the first success.
    pub last_success_unix_seconds: u64,
}
impl OtlpExportDiagnostics {
    /// Loads the current export counters without blocking the push loop.
    #[must_use]
    pub fn snapshot(&self) -> OtlpExportSnapshot {
        OtlpExportSnapshot {
            successes: self.inner.successes.load(Ordering::Relaxed),
            failures: self.inner.failures.load(Ordering::Relaxed),
            last_success_unix_seconds: self.inner.last_success_unix_seconds.load(Ordering::Relaxed),
        }
    }
}

impl MetricsProviderBuilder {
    /// The standard SDK owns cumulative aggregation and its one periodic worker.
    /// One observation feeds both readers; requests never run in product call paths.
    /// # Errors
    /// Returns a redacted error if configuration is invalid or the HTTP client cannot be created.
    pub fn with_otlp(
        mut self,
        config: OtlpMetricsConfig,
    ) -> MetricResult<(Self, OtlpExportDiagnostics)> {
        config.validate()?;
        if self.otlp_diagnostics.is_some() {
            return Err(MetricError::config(
                "otlp",
                MetricConfigProblem::AlreadyConfigured,
            ));
        }
        let interval = config.interval;
        let diagnostics = OtlpExportDiagnostics::default();
        let exporter = HttpExporter::new(config, diagnostics.clone())?;
        self.sdk = self.sdk.with_reader(
            PeriodicReader::builder(exporter)
                .with_interval(interval)
                .build(),
        );
        self.otlp_diagnostics = Some(diagnostics.clone());
        self.enabled = true;
        Ok((self, diagnostics))
    }
}

struct HttpExporter {
    config: OtlpMetricsConfig,
    client: reqwest::blocking::Client,
    diagnostics: OtlpExportDiagnostics,
    /// Every interval exports again, so a collector outage warns once (#294).
    export_failing: aster_forge_logging::FailureEdge,
}

impl HttpExporter {
    /// The client configuration: the product's builder, or Forge's direct-connection default,
    /// with only the exporter's deadlines applied on top.
    fn http_builder(config: &OtlpMetricsConfig) -> aster_forge_http::HttpClientBuilder {
        match &config.outbound_http {
            Some(builder) => builder.clone(),
            None => aster_forge_http::HttpClient::builder().no_proxy(),
        }
        .timeout(config.timeout)
        .connect_timeout(config.timeout)
    }

    fn new(config: OtlpMetricsConfig, diagnostics: OtlpExportDiagnostics) -> MetricResult<Self> {
        let builder = Self::http_builder(&config);
        // reqwest's blocking client must be built outside an async runtime.
        let client = std::thread::spawn(move || builder.build_blocking())
            .join()
            .map_err(|_| MetricError::Initialization)?
            .map_err(|_| MetricError::Initialization)?;
        Ok(Self {
            config,
            client,
            diagnostics,
            export_failing: aster_forge_logging::FailureEdge::default(),
        })
    }

    fn send(&self, metrics: &ResourceMetrics) -> MetricResult<()> {
        use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
        for scope in metrics.scope_metrics() {
            for metric in scope.metrics() {
                if let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data()
                    && sum
                        .data_points()
                        .any(|point| i64::try_from(point.value()).is_err())
                {
                    return Err(MetricError::InvalidValue);
                }
            }
        }
        let request: ExportMetricsServiceRequest = metrics.into();
        if request.encoded_len() > self.config.max_request_bytes {
            return Err(MetricError::Export);
        }
        let mut builder = self
            .client
            .post(&self.config.endpoint)
            .header(reqwest::header::CONTENT_TYPE, "application/x-protobuf");
        for (key, value) in &self.config.headers {
            builder = builder.header(key, value);
        }
        let response = builder
            .body(request.encode_to_vec())
            .send()
            .map_err(|_| MetricError::Export)?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(MetricError::Export);
        }
        let mut bytes = Vec::new();
        response
            .take((self.config.max_response_bytes as u64).saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|_| MetricError::Export)?;
        if bytes.len() > self.config.max_response_bytes {
            return Err(MetricError::Export);
        }
        let response = ExportMetricsServiceResponse::decode(bytes.as_slice())
            .map_err(|_| MetricError::Export)?;
        if response.partial_success.is_some_and(|partial| {
            partial.rejected_data_points > 0 || !partial.error_message.is_empty()
        }) {
            return Err(MetricError::Export);
        }
        Ok(())
    }
}

impl HttpExporter {
    /// Counts an export result and logs it, edge-triggered: the first failure of an outage at
    /// WARN, repeats at DEBUG, the first success after it at INFO.
    fn record(&self, result: Result<&(), &MetricError>) {
        match result {
            Ok(()) => {
                self.diagnostics
                    .inner
                    .successes
                    .fetch_add(1, Ordering::Relaxed);
                // A diagnostics timestamp for operators, never stored or compared by Forge; a
                // clock before the Unix epoch reads as zero, like "no success yet".
                #[expect(
                    clippy::disallowed_methods,
                    reason = "exemption 4 of #404: an operator diagnostic, never stored or compared; aster_forge_metrics has no aster_forge_db outside its db feature"
                )]
                let now =
                    aster_forge_utils::time::TimeSource::now(&aster_forge_utils::time::SystemClock);
                self.diagnostics.inner.last_success_unix_seconds.store(
                    u64::try_from(now.timestamp()).unwrap_or_default(),
                    Ordering::Relaxed,
                );
                if self.export_failing.recovered() {
                    aster_forge_logging::info!("OTLP metrics export recovered");
                }
            }
            Err(error) => {
                self.diagnostics
                    .inner
                    .failures
                    .fetch_add(1, Ordering::Relaxed);
                if self.export_failing.failed() {
                    aster_forge_logging::warn!(
                        error = error as &dyn std::error::Error,
                        "OTLP metrics export failed; retrying with the next snapshot"
                    );
                } else {
                    aster_forge_logging::debug!(
                        error = error as &dyn std::error::Error,
                        "OTLP metrics export failed; retrying with the next snapshot"
                    );
                }
            }
        }
    }
}

impl PushMetricExporter for HttpExporter {
    fn export(
        &self,
        metrics: &ResourceMetrics,
    ) -> impl std::future::Future<Output = OTelSdkResult> + Send {
        // PeriodicReader executes this on its dedicated thread. The blocking
        // HTTP send runs here, before the returned future is polled, so the
        // future is already resolved. No hidden retry queue: a failure is
        // retried with the next cumulative snapshot.
        let result = self.send(metrics);
        self.record(result.as_ref());
        std::future::ready(
            result.map_err(|_| OTelSdkError::InternalFailure("OTLP metrics export failed".into())),
        )
    }
    fn force_flush(&self) -> OTelSdkResult {
        Ok(())
    }
    fn shutdown_with_timeout(&self, _timeout: Duration) -> OTelSdkResult {
        Ok(())
    }
    fn temporality(&self) -> Temporality {
        Temporality::Cumulative
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{MetricDescriptor, MetricsProvider, ProductCounter};
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };

    fn receiver(status: &str, response: Vec<u8>) -> (String, std::thread::JoinHandle<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/v1/metrics", listener.local_addr().unwrap());
        let status = status.to_owned();
        let thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut data = Vec::new();
            let mut buffer = [0_u8; 4096];
            loop {
                let count = stream.read(&mut buffer).unwrap();
                assert!(count > 0);
                data.extend_from_slice(&buffer[..count]);
                if let Some(offset) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = std::str::from_utf8(&data[..offset])
                        .unwrap()
                        .to_ascii_lowercase();
                    let length: usize = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: "))
                        .unwrap()
                        .parse()
                        .unwrap();
                    if data.len() >= offset + 4 + length {
                        assert!(headers.contains("authorization: static-secret"));
                        let _ = write!(
                            stream,
                            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            response.len()
                        );
                        let _ = stream.write_all(&response);
                        return data[offset + 4..offset + 4 + length].to_vec();
                    }
                }
            }
        });
        (endpoint, thread)
    }

    fn config(endpoint: String) -> OtlpMetricsConfig {
        OtlpMetricsConfig {
            endpoint,
            headers: BTreeMap::from([("authorization".into(), "static-secret".into())]),
            timeout: Duration::from_millis(250),
            interval: Duration::from_mins(1),
            max_request_bytes: 1024 * 1024,
            max_response_bytes: 1024,
            outbound_http: outbound_http(),
        }
    }

    /// Forge's default; the tests' product compiles one backend into `aster_forge_http`.
    pub(crate) fn outbound_http() -> Option<aster_forge_http::HttpClientBuilder> {
        None
    }

    /// An `https` endpoint needs a TLS backend in `aster_forge_http`: validation passes with one
    /// and fails at startup with the shared error without one; `http` needs none. Which branch
    /// runs depends on the build (no backend in this crate's own sets, one in workspace builds).
    #[test]
    fn an_https_endpoint_requires_a_tls_backend() {
        let https = config("https://collector.invalid/v1/metrics".into());
        match aster_forge_http::require_tls("an https:// OTLP metrics endpoint") {
            Ok(()) => assert!(matches!(https.validate(), Ok(()))),
            Err(missing) => {
                let error = https.validate().expect_err("no TLS backend");
                assert!(matches!(error, MetricError::Tls(found) if found == missing));
                assert_eq!(
                    error.to_string(),
                    "the metrics configuration requires TLS, which this build lacks"
                );
                let source = std::error::Error::source(&error)
                    .expect("the shared error")
                    .to_string();
                assert!(source.contains("`rustls-aws-lc-rs`"), "{source}");
            }
        }
        assert!(matches!(
            config("http://collector.invalid/v1/metrics".into()).validate(),
            Ok(())
        ));
    }
    #[test]
    fn default_outbound_http_uses_the_compiled_backend_without_a_proxy() {
        let mut config = config("http://127.0.0.1:9/v1/metrics".into());
        config.outbound_http = None;
        let http = HttpExporter::http_builder(&config).settings();
        HttpExporter::new(config, OtlpExportDiagnostics::default()).unwrap();
        assert_eq!(http.proxy, aster_forge_http::HttpProxySetting::Disabled);
        assert_eq!(http.timeout, Some(Duration::from_millis(250)));
        assert_eq!(http.connect_timeout, Duration::from_millis(250));
    }

    #[test]
    fn product_builder_keeps_its_proxy_and_takes_the_exporter_deadlines() {
        {
            let mut config = config("http://127.0.0.1:9/v1/metrics".into());
            config.outbound_http = Some(
                aster_forge_http::HttpClient::builder()
                    .proxy(reqwest::Proxy::all("http://127.0.0.1:3128").unwrap())
                    .timeout(Duration::from_secs(50))
                    .connect_timeout(Duration::from_secs(40)),
            );
            let http = HttpExporter::http_builder(&config).settings();
            HttpExporter::new(config, OtlpExportDiagnostics::default()).unwrap();
            assert_eq!(http.proxy, aster_forge_http::HttpProxySetting::Explicit);
            assert_eq!(http.timeout, Some(Duration::from_millis(250)));
            assert_eq!(http.connect_timeout, Duration::from_millis(250));
        }
    }

    #[test]
    fn product_builder_without_a_proxy_override_keeps_system_proxies() {
        let mut config = config("http://127.0.0.1:9/v1/metrics".into());
        config.outbound_http = Some(aster_forge_http::HttpClient::builder());
        let http = HttpExporter::http_builder(&config).settings();
        HttpExporter::new(config, OtlpExportDiagnostics::default()).unwrap();
        assert_eq!(http.proxy, aster_forge_http::HttpProxySetting::System);
    }

    #[tokio::test]
    async fn http_status_attributes_are_integers_for_completed_and_failed_streams() {
        use crate::{InfrastructureMetricsRecorder, MetricsRecorder};
        use opentelemetry_proto::tonic::{common::v1::any_value::Value, metrics::v1::metric::Data};
        let (endpoint, received) = receiver("200 OK", Vec::new());
        let (builder, _) = MetricsProvider::builder()
            .with_resource(crate::MetricsResource {
                service_name: "example".into(),
                node_mode: "follower".into(),
                role: "worker".into(),
                ..Default::default()
            })
            .unwrap()
            .with_otlp(config(endpoint))
            .unwrap();
        let provider = builder.build().unwrap();
        let recorder = InfrastructureMetricsRecorder::new(provider.clone()).unwrap();
        recorder.record_http_request("GET", "https", "/completed", 200, 0.125);
        recorder.record_http_stream_failure("GET", "https", "/failed", 206, 0.25, false);
        recorder.record_http_stream_failure("GET", "http", "", 0, 0.5, true);
        provider.force_flush(Duration::from_secs(2)).await.unwrap();
        let bytes = received.join().unwrap();
        assert!(matches!(
            provider.shutdown(Duration::from_secs(2)).await,
            Err(MetricError::Shutdown)
        ));
        let request = ExportMetricsServiceRequest::decode(bytes.as_slice()).unwrap();
        let attributes = &request.resource_metrics[0]
            .resource
            .as_ref()
            .unwrap()
            .attributes;
        for (key, expected) in [
            ("service.name", "example"),
            ("aster.node.mode", "follower"),
            ("aster.role", "worker"),
        ] {
            let attribute = attributes
                .iter()
                .find(|attribute| attribute.key == key)
                .unwrap();
            assert_eq!(
                attribute.value.as_ref().unwrap().value,
                Some(Value::StringValue(expected.into()))
            );
        }
        let metric = request
            .resource_metrics
            .iter()
            .flat_map(|r| &r.scope_metrics)
            .flat_map(|s| &s.metrics)
            .find(|m| m.name == "http.server.request.duration")
            .unwrap();
        let Some(Data::Histogram(histogram)) = &metric.data else {
            panic!("HTTP duration must be a histogram");
        };
        assert_eq!(histogram.data_points.len(), 3);
        for (route, status, error) in [
            (Some("/completed"), Some(200), None),
            (Some("/failed"), Some(206), Some("other")),
            (None, None, Some("canceled")),
        ] {
            let point = histogram
                .data_points
                .iter()
                .find(|point| {
                    point
                        .attributes
                        .iter()
                        .find(|a| a.key == "http.route")
                        .and_then(|a| a.value.as_ref())
                        .and_then(|v| v.value.as_ref())
                        == route.map(|r| Value::StringValue(r.into())).as_ref()
                })
                .unwrap();
            let attr = |key: &str| {
                point
                    .attributes
                    .iter()
                    .find(|a| a.key == key)
                    .and_then(|a| a.value.as_ref())
                    .and_then(|v| v.value.clone())
            };
            assert_eq!(point.count, 1);
            assert_eq!(
                attr("http.response.status_code"),
                status.map(Value::IntValue)
            );
            assert_eq!(
                attr("error.type"),
                error.map(|e| Value::StringValue(e.into()))
            );
            assert_eq!(
                attr("http.request.method"),
                Some(Value::StringValue("GET".into()))
            );
        }
    }

    #[tokio::test]
    async fn otlp_only_and_dual_readers_export_one_cumulative_schema() {
        for pull in [false, true] {
            let (endpoint, received) = receiver("200 OK", Vec::new());
            let builder = MetricsProvider::builder();
            #[cfg(feature = "backend-prometheus")]
            let builder = if pull {
                builder.with_prometheus().unwrap()
            } else {
                builder
            };
            #[cfg(not(feature = "backend-prometheus"))]
            let _ = pull;
            let (builder, diagnostics) = builder.with_otlp(config(endpoint)).unwrap();
            let provider = builder.build().unwrap();
            let handles = provider
                .register_batch(&[MetricDescriptor::counter(
                    "file",
                    "bytes",
                    "Bytes.",
                    &["direction"],
                )
                .with_unit("By")])
                .unwrap();
            let counter = ProductCounter::from_handle(handles[0].clone()).unwrap();
            counter.inc(&["ingress"], 5);
            counter.inc(&["ingress"], 7);
            provider.force_flush(Duration::from_secs(2)).await.unwrap();
            let request =
                ExportMetricsServiceRequest::decode(received.join().unwrap().as_slice()).unwrap();
            let metric = &request.resource_metrics[0].scope_metrics[0].metrics[0];
            assert_eq!(metric.name, "file.bytes");
            assert_eq!(metric.unit, "By");
            let Some(opentelemetry_proto::tonic::metrics::v1::metric::Data::Sum(sum)) =
                &metric.data
            else {
                panic!("expected sum");
            };
            assert_eq!(sum.aggregation_temporality, 2); // cumulative
            assert_eq!(
                sum.data_points[0].value,
                Some(opentelemetry_proto::tonic::metrics::v1::number_data_point::Value::AsInt(12))
            );
            assert_eq!(sum.data_points[0].attributes[0].key, "direction");
            assert_eq!(diagnostics.snapshot().successes, 1);
            #[cfg(feature = "backend-prometheus")]
            if pull {
                let output = provider
                    .export_prometheus(Duration::from_secs(1))
                    .await
                    .unwrap();
                assert!(output.contains("file_bytes_bytes_total{direction=\"ingress\"} 12"));
                assert_eq!(
                    diagnostics.snapshot().successes,
                    1,
                    "scraping must not push"
                );
            }
            // The server accepted one request. Shutdown's last export may fail,
            // but cannot block beyond the explicit network deadline.
            assert!(matches!(
                provider.shutdown(Duration::from_secs(2)).await,
                Err(MetricError::Shutdown)
            ));
        }
    }

    #[tokio::test]
    async fn rejection_is_locally_observable_without_secret_details() {
        let (endpoint, received) =
            receiver("401 Unauthorized", b"secret remote diagnostics".to_vec());
        let cfg = config(endpoint);
        assert!(!format!("{cfg:?}").contains("static-secret"));
        let (builder, diagnostics) = MetricsProvider::builder().with_otlp(cfg).unwrap();
        let provider = builder.build().unwrap();
        let handle = provider
            .register_batch(&[MetricDescriptor::counter(
                "test",
                "events_total",
                "Events.",
                &[],
            )])
            .unwrap()
            .remove(0);
        ProductCounter::from_handle(handle).unwrap().inc(&[], 1);
        let _ = provider.force_flush(Duration::from_secs(2)).await;
        received.join().unwrap();
        assert_eq!(diagnostics.snapshot().failures, 1);
        assert_eq!(diagnostics.snapshot().last_success_unix_seconds, 0);
        assert!(matches!(
            provider.shutdown(Duration::from_secs(2)).await,
            Err(MetricError::Shutdown)
        ));
    }

    #[test]
    fn an_export_outage_warns_once_and_logs_its_recovery() {
        use aster_forge_logging::{Level, test_support::CapturedLogs};

        let exporter = HttpExporter::new(
            config("http://127.0.0.1:9/v1/metrics".into()),
            OtlpExportDiagnostics::default(),
        )
        .unwrap();
        let logs = CapturedLogs::new();
        logs.capture(|| {
            for _ in 0..4 {
                exporter.record(Err(&MetricError::Export));
            }
            exporter.record(Ok(&()));
            exporter.record(Ok(&()));
        });

        let events = logs.events();
        let levels: Vec<Level> = events.iter().map(|event| event.level).collect();
        assert_eq!(
            levels,
            [
                Level::Warn,
                Level::Debug,
                Level::Debug,
                Level::Debug,
                Level::Info
            ]
        );
        assert_eq!(events[0].field("error"), Some("metrics export failed"));
        assert_eq!(events[4].message, "OTLP metrics export recovered");
        assert_eq!(exporter.diagnostics.snapshot().failures, 4);
        assert_eq!(exporter.diagnostics.snapshot().successes, 2);
        assert!(!logs.text().contains("127.0.0.1"));
        assert!(!logs.text().contains("static-secret"));
    }

    #[test]
    fn configuration_errors_are_redacted_and_bounded() {
        let mut cfg = config("https://user:secret@collector.invalid/v1/metrics".into());
        assert!(matches!(
            cfg.validate(),
            Err(MetricError::InvalidConfiguration {
                field: "observability.otlp_metrics.endpoint",
                problem: MetricConfigProblem::NotPlainEndpoint,
            })
        ));
        assert!(!cfg.validate().unwrap_err().to_string().contains("secret"));
        cfg.endpoint = "http://127.0.0.1:4318/v1/metrics".into();
        cfg.headers.insert("content-type".into(), "bad".into());
        assert!(cfg.validate().is_err());
        cfg.headers.remove("content-type");
        cfg.timeout = Duration::ZERO;
        assert!(cfg.validate().is_err());
    }
    #[test]
    fn transport_rejects_partial_success_malformed_oversized_and_redirect_responses() {
        use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsPartialSuccess;
        let partial = ExportMetricsServiceResponse {
            partial_success: Some(ExportMetricsPartialSuccess {
                rejected_data_points: 1,
                error_message: "remote-secret".into(),
            }),
        }
        .encode_to_vec();
        for (status, response, limit) in [
            ("200 OK", partial, 1024),
            ("200 OK", vec![0xff], 1024),
            ("200 OK", vec![0; 1025], 1024),
            ("307 Temporary Redirect", Vec::new(), 1024),
        ] {
            let (endpoint, received) = receiver(status, response);
            let mut config = config(endpoint);
            config.max_response_bytes = limit;
            let exporter = HttpExporter::new(config, OtlpExportDiagnostics::default()).unwrap();
            assert!(matches!(
                exporter.send(&ResourceMetrics::default()),
                Err(MetricError::Export)
            ));
            received.join().unwrap();
        }
    }

    /// The collector is unresponsive by construction: the listener stays bound, so the kernel
    /// completes the TCP handshake and queues the connection, but nothing ever accepts, reads or
    /// answers it. No server thread or sleep decides when the collector gives up, so the export
    /// can only return through its own deadline. The send runs on its own thread and the test
    /// waits for it with a bound of its own: an exporter that loses its deadline fails here
    /// instead of hanging. Dropping the listener (also on that failure's unwind) resets the
    /// queued connection, which releases a send still waiting.
    #[test]
    fn unresponsive_collector_is_bounded_by_the_explicit_network_timeout() {
        const EXPORT_TIMEOUT: Duration = Duration::from_millis(100);
        const TEST_BOUND: Duration = Duration::from_secs(10);
        let collector = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut config = config(format!(
            "http://{}/v1/metrics",
            collector.local_addr().unwrap()
        ));
        config.timeout = EXPORT_TIMEOUT;
        let exporter = HttpExporter::new(config, OtlpExportDiagnostics::default()).unwrap();
        let (done, outcome) = std::sync::mpsc::channel();
        let client = std::thread::spawn(move || {
            let start = std::time::Instant::now();
            let result = exporter.send(&ResourceMetrics::default());
            let _ = done.send((result, start.elapsed()));
        });
        let (result, elapsed) = outcome.recv_timeout(TEST_BOUND).unwrap_or_else(|error| {
            panic!("the export did not return within {TEST_BOUND:?} ({error}): no deadline applies")
        });
        assert!(matches!(result, Err(MetricError::Export)));
        assert!(
            elapsed >= EXPORT_TIMEOUT,
            "the export failed after {elapsed:?}, before its {EXPORT_TIMEOUT:?} deadline, so \
             something other than the deadline ended it"
        );
        client.join().unwrap();
        drop(collector);
    }
}
