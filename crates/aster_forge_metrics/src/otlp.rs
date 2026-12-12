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
        #[expect(
            clippy::map_err_ignore,
            reason = "the problem enum classifies the refusal, and the configured value never \
                      reaches the error (R1)"
        )]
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
            #[expect(
                clippy::map_err_ignore,
                reason = "the problem enum classifies the refusal, and the configured value never \
                          reaches the error (R1)"
            )]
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
        #[expect(
            clippy::map_err_ignore,
            reason = "a thread's panic payload cannot become a source, and the client builder's \
                      error is reqwest's, which `MetricError` never keeps (R4)"
        )]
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
        #[expect(
            clippy::map_err_ignore,
            reason = "reqwest's error can carry the endpoint URL, which never reaches an error \
                      (R4); `record` counts and edge-logs the failure"
        )]
        let response = builder
            .body(request.encode_to_vec())
            .send()
            .map_err(|_| MetricError::Export)?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(MetricError::Export);
        }
        let mut bytes = Vec::new();
        #[expect(
            clippy::map_err_ignore,
            reason = "the body read fails with reqwest's error inside an `io::Error`, which can \
                      carry the endpoint URL (R4); `record` counts and edge-logs the failure"
        )]
        response
            .take((self.config.max_response_bytes as u64).saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|_| MetricError::Export)?;
        if bytes.len() > self.config.max_response_bytes {
            return Err(MetricError::Export);
        }
        #[expect(
            clippy::map_err_ignore,
            reason = "prost's `DecodeError` describes the collector's reply bytes, which never go \
                      into an error; `record` counts and edge-logs the failure"
        )]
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
                if self.export_failing.recovered() == aster_forge_logging::Recovery::RunEnded {
                    aster_forge_logging::info!("OTLP metrics export recovered");
                }
            }
            Err(error) => {
                self.diagnostics
                    .inner
                    .failures
                    .fetch_add(1, Ordering::Relaxed);
                if self.export_failing.failed() == aster_forge_logging::FailureRun::Started {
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
        #[expect(
            clippy::map_err_ignore,
            reason = "the SDK's error takes only a message; `record` has already recorded the \
                      failure"
        )]
        let result =
            result.map_err(|_| OTelSdkError::InternalFailure("OTLP metrics export failed".into()));
        std::future::ready(result)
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
pub(crate) mod tests;
