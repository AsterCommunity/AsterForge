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
    /// Push cadence; between one second and one hour. Failure logs edge-trigger on each attempt
    /// without hysteresis, so the lower bound bounds an alternating success/failure run to one
    /// WARN and one INFO per second.
    pub interval: Duration,
    /// Upper bound for one encoded export request body (at most 64 MiB). A snapshot whose
    /// encoded request exceeds it is refused whole and retried on the next interval; its encoded
    /// size stays in [`OtlpExportSnapshot::last_request_bytes`] and the first failure of a run
    /// warns with both sizes.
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
    dropped_data_points: AtomicU64,
    last_request_bytes: AtomicU64,
    consecutive_failures: AtomicU64,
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
    /// `u64` sum data points skipped from completed exports because their value exceeds the
    /// OTLP signed `int64` range, since provider startup.
    pub dropped_data_points: u64,
    /// Encoded size in bytes of the most recent export request built, whether or not it was
    /// sent; zero before the first attempt. A value above
    /// [`OtlpMetricsConfig::max_request_bytes`] means the snapshot was refused without sending,
    /// so a permanent oversized snapshot is visible here instead of only as a failure count.
    pub last_request_bytes: u64,
    /// Consecutive failed export attempts since the last success; zero before any failure and
    /// after a success. A collector permanently rejecting the snapshot keeps this growing.
    pub consecutive_failures: u64,
}
impl OtlpExportDiagnostics {
    /// Loads the current export counters without blocking the push loop.
    #[must_use]
    pub fn snapshot(&self) -> OtlpExportSnapshot {
        OtlpExportSnapshot {
            successes: self.inner.successes.load(Ordering::Relaxed),
            failures: self.inner.failures.load(Ordering::Relaxed),
            last_success_unix_seconds: self.inner.last_success_unix_seconds.load(Ordering::Relaxed),
            dropped_data_points: self.inner.dropped_data_points.load(Ordering::Relaxed),
            last_request_bytes: self.inner.last_request_bytes.load(Ordering::Relaxed),
            consecutive_failures: self.inner.consecutive_failures.load(Ordering::Relaxed),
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

/// What one export attempt sent besides its result.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ExportReport {
    /// `u64` sum data points skipped because their value exceeds OTLP's signed `int64` range.
    dropped_data_points: u64,
}

/// Consecutive failed exports after which one escalation WARN names a run that is not healing;
/// otherwise repeats stay at DEBUG. Permanent causes (a snapshot always above
/// `max_request_bytes`, a collector rejecting the same data points) still accumulate
/// [`OtlpExportSnapshot::consecutive_failures`].
const FAILURE_ESCALATION_AFTER: u64 = 10;

struct HttpExporter {
    config: OtlpMetricsConfig,
    client: reqwest::blocking::Client,
    diagnostics: OtlpExportDiagnostics,
    /// Every interval exports again, so a collector outage warns once (#294).
    export_failing: aster_forge_logging::FailureEdge,
    /// Out-of-range data points stay in the cumulative snapshot, so a drop run warns once (#905).
    drop_failing: aster_forge_logging::FailureEdge,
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
            drop_failing: aster_forge_logging::FailureEdge::default(),
        })
    }

    fn send(&self, metrics: &ResourceMetrics) -> MetricResult<ExportReport> {
        let (request, report) = build_request(metrics);
        let request_bytes = request.encoded_len();
        self.diagnostics.inner.last_request_bytes.store(
            u64::try_from(request_bytes).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
        if request_bytes > self.config.max_request_bytes {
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
        Ok(report)
    }
}

/// Build the wire request, skipping `u64` sum data points that OTLP's signed `int64` value cannot
/// represent (the SDK conversion silently writes zero for them) and counting them instead of
/// failing the whole snapshot. A metric left with no data points is omitted.
fn build_request(metrics: &ResourceMetrics) -> (ExportMetricsServiceRequest, ExportReport) {
    use opentelemetry_proto::tonic::metrics::v1::metric::Data as ProtoMetricData;
    use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};

    // The pinned opentelemetry-proto conversion maps scopes, metrics, and sum data points
    // one-to-one in order, so zipping the SDK data with the wire request pairs each value with
    // its own data point.
    let mut request: ExportMetricsServiceRequest = metrics.into();
    let mut report = ExportReport::default();
    let mut source_scopes = metrics.scope_metrics();
    for resource in &mut request.resource_metrics {
        for wire_scope in &mut resource.scope_metrics {
            let Some(scope) = source_scopes.next() else {
                break;
            };
            let mut kept_metrics = Vec::with_capacity(wire_scope.metrics.len());
            for (metric, mut wire_metric) in
                scope.metrics().zip(std::mem::take(&mut wire_scope.metrics))
            {
                if let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data()
                    && let Some(ProtoMetricData::Sum(wire_sum)) = wire_metric.data.as_mut()
                {
                    let points = std::mem::take(&mut wire_sum.data_points);
                    wire_sum.data_points = points
                        .into_iter()
                        .zip(sum.data_points())
                        .filter_map(|(wire_point, source_point)| {
                            if i64::try_from(source_point.value()).is_err() {
                                report.dropped_data_points =
                                    report.dropped_data_points.saturating_add(1);
                                None
                            } else {
                                Some(wire_point)
                            }
                        })
                        .collect();
                    if wire_sum.data_points.is_empty() {
                        continue;
                    }
                }
                kept_metrics.push(wire_metric);
            }
            wire_scope.metrics = kept_metrics;
        }
    }
    (request, report)
}

impl HttpExporter {
    /// Counts an export result and logs it, edge-triggered: the first failure of an outage at
    /// WARN, repeats at DEBUG, the first success after it at INFO. A request refused for
    /// exceeding `max_request_bytes` warns with its size and the limit; a failure run that
    /// reaches [`FAILURE_ESCALATION_AFTER`] emits one escalation WARN. Skipped out-of-range data
    /// points follow the same edge on their own run.
    fn record(&self, result: Result<&ExportReport, &MetricError>) {
        match result {
            Ok(report) => {
                self.diagnostics
                    .inner
                    .successes
                    .fetch_add(1, Ordering::Relaxed);
                self.diagnostics
                    .inner
                    .consecutive_failures
                    .store(0, Ordering::Relaxed);
                if report.dropped_data_points > 0 {
                    self.diagnostics
                        .inner
                        .dropped_data_points
                        .fetch_add(report.dropped_data_points, Ordering::Relaxed);
                }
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
                if report.dropped_data_points == 0 {
                    if self.drop_failing.recovered() == aster_forge_logging::Recovery::RunEnded {
                        aster_forge_logging::info!(
                            "OTLP metrics export no longer skips out-of-range data points"
                        );
                    }
                } else if self.drop_failing.failed() == aster_forge_logging::FailureRun::Started {
                    aster_forge_logging::warn!(
                        dropped_data_points = report.dropped_data_points,
                        "OTLP metrics export skipped out-of-range u64 data points"
                    );
                } else {
                    aster_forge_logging::debug!(
                        dropped_data_points = report.dropped_data_points,
                        "OTLP metrics export skipped out-of-range u64 data points"
                    );
                }
            }
            Err(error) => {
                self.diagnostics
                    .inner
                    .failures
                    .fetch_add(1, Ordering::Relaxed);
                let consecutive = self
                    .diagnostics
                    .inner
                    .consecutive_failures
                    .fetch_add(1, Ordering::Relaxed)
                    .saturating_add(1);
                let run = self.export_failing.failed();
                if consecutive == FAILURE_ESCALATION_AFTER {
                    aster_forge_logging::warn!(
                        error = error as &dyn std::error::Error,
                        consecutive_failures = consecutive,
                        "OTLP metrics export keeps failing; snapshots are still rejected"
                    );
                    return;
                }
                let request_bytes = self
                    .diagnostics
                    .inner
                    .last_request_bytes
                    .load(Ordering::Relaxed);
                let max_request_bytes =
                    u64::try_from(self.config.max_request_bytes).unwrap_or(u64::MAX);
                if request_bytes > max_request_bytes {
                    if run == aster_forge_logging::FailureRun::Started {
                        aster_forge_logging::warn!(
                            error = error as &dyn std::error::Error,
                            request_bytes,
                            max_request_bytes,
                            "OTLP metrics export request exceeds max_request_bytes; the snapshot \
                             was not sent"
                        );
                    } else {
                        aster_forge_logging::debug!(
                            error = error as &dyn std::error::Error,
                            request_bytes,
                            max_request_bytes,
                            "OTLP metrics export request exceeds max_request_bytes; the snapshot \
                             was not sent"
                        );
                    }
                } else if run == aster_forge_logging::FailureRun::Started {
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
        let result = result
            .map(|_report| ())
            .map_err(|_| OTelSdkError::InternalFailure("OTLP metrics export failed".into()));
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
