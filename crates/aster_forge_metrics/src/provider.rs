//! Explicit instance ownership, atomic schema registration and bounded collection.

use crate::instruments::ProviderShared;
use crate::{
    MetricConfigProblem, MetricDescriptor, MetricError, MetricHandle, MetricKind, MetricResult,
};
use aster_forge_utils::reverse_dns::ReverseDns;
use opentelemetry::metrics::{Meter, MeterProvider};
use opentelemetry_sdk::{Resource, metrics::SdkMeterProvider};
use parking_lot::Mutex;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::Semaphore;

/// Limits apply to each instance and cannot be overridden by SDK environment variables.
#[derive(Clone, Debug)]
pub struct MetricsLimits {
    /// Maximum number of instruments one instance may register.
    pub max_instruments: usize,
    /// Maximum distinct label combinations retained per instrument.
    pub max_series_per_instrument: usize,
    /// Maximum byte length of one label value.
    pub max_label_bytes: usize,
    /// Maximum total series across all instruments of one instance.
    pub max_total_series: usize,
    /// Maximum encoded size of one exposition (Prometheus gather) response.
    pub max_exposition_bytes: usize,
}

impl Default for MetricsLimits {
    fn default() -> Self {
        Self {
            max_instruments: 512,
            max_series_per_instrument: 4096,
            max_label_bytes: 256,
            max_total_series: 16384,
            max_exposition_bytes: 16 * 1024 * 1024,
        }
    }
}

/// Bounded deployment identity, separate from instrument labels and product IDs.
#[derive(Clone, Debug, Default)]
pub struct MetricsResource {
    /// Logical service identity; must be non-empty.
    pub service_name: String,
    /// Service build version; empty omits the attribute.
    pub service_version: String,
    /// Deployment environment name; empty omits the attribute.
    pub environment: String,
    /// Product-defined node mode, independent of process role; empty omits the attribute.
    pub node_mode: String,
    /// Process responsibility within the service, independent of node mode.
    pub role: String,
    /// Unique identity of this process instance; empty omits the attribute.
    pub instance_id: String,
}

/// Builder with independent pull and push capabilities. No global SDK provider is installed.
pub struct MetricsProviderBuilder {
    pub(crate) sdk: opentelemetry_sdk::metrics::MeterProviderBuilder,
    limits: MetricsLimits,
    profile: Option<(String, String)>,
    pub(crate) enabled: bool,
    #[cfg(feature = "backend-prometheus")]
    registry: Option<prometheus::Registry>,
    #[cfg(feature = "otlp")]
    pub(crate) otlp_diagnostics: Option<crate::OtlpExportDiagnostics>,
}

impl MetricsProviderBuilder {
    /// Overrides the default per-instance cardinality and exposition limits.
    #[must_use]
    pub fn with_limits(mut self, limits: MetricsLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Explicit resource attributes only; SDK environment resource detectors are excluded.
    /// # Errors
    /// Returns a redacted error for an empty service name or oversized/control-character attributes.
    pub fn with_resource(mut self, resource: MetricsResource) -> MetricResult<Self> {
        if resource.service_name.is_empty() {
            return Err(MetricError::config(
                "service.name",
                MetricConfigProblem::Empty,
            ));
        }
        let mut attributes = Vec::new();
        for (key, value) in [
            ("service.name", resource.service_name),
            ("service.version", resource.service_version),
            ("deployment.environment.name", resource.environment),
            ("aster.node.mode", resource.node_mode),
            ("aster.role", resource.role),
            ("service.instance.id", resource.instance_id),
        ] {
            if value.len() > 128 {
                return Err(MetricError::config(
                    key,
                    MetricConfigProblem::TooLong { max_bytes: 128 },
                ));
            }
            if value.chars().any(char::is_control) {
                return Err(MetricError::config(
                    key,
                    MetricConfigProblem::ContainsControl,
                ));
            }
            if !value.is_empty() {
                attributes.push(opentelemetry::KeyValue::new(key, value));
            }
        }
        self.sdk = self.sdk.with_resource(
            Resource::builder_empty()
                .with_attributes(attributes)
                .build(),
        );
        Ok(self)
    }

    /// Adds the product's reverse-DNS namespace (`service.namespace`) and the schema version to
    /// the explicit Resource. The namespace is valid by construction (at most 128 bytes).
    /// # Errors
    /// Rejects an empty, oversized (over 128 bytes) or control-character version.
    pub fn with_profile(mut self, namespace: &ReverseDns, version: &str) -> MetricResult<Self> {
        let problem = if version.trim().is_empty() {
            Some(MetricConfigProblem::Empty)
        } else if version.len() > 128 {
            Some(MetricConfigProblem::TooLong { max_bytes: 128 })
        } else if version.chars().any(char::is_control) {
            Some(MetricConfigProblem::ContainsControl)
        } else {
            None
        };
        if let Some(problem) = problem {
            return Err(MetricError::config("metrics.profile.version", problem));
        }
        self.profile = Some((namespace.as_str().to_owned(), version.to_owned()));
        Ok(self)
    }

    #[cfg(feature = "backend-prometheus")]
    /// # Errors
    /// Returns an error if pull export is already configured or its reader cannot be created.
    pub fn with_prometheus(mut self) -> MetricResult<Self> {
        if self.registry.is_some() {
            return Err(MetricError::config(
                "prometheus",
                MetricConfigProblem::AlreadyConfigured,
            ));
        }
        let registry = prometheus::Registry::new();
        #[expect(
            clippy::map_err_ignore,
            reason = "`MetricError` keeps no third-party error (R4); the variant classifies the \
                      failure"
        )]
        let reader = opentelemetry_prometheus::exporter()
            .with_registry(registry.clone())
            .with_resource_selector(opentelemetry_prometheus::ResourceSelector::All)
            .scope_info_enabled(false)
            .build()
            .map_err(|_| MetricError::Initialization)?;
        self.sdk = self.sdk.with_reader(reader);
        self.registry = Some(registry);
        self.enabled = true;
        Ok(self)
    }

    /// Reader injection also permits deterministic tests and custom exporters.
    #[must_use]
    pub fn with_reader<R: opentelemetry_sdk::metrics::reader::MetricReader>(
        mut self,
        reader: R,
    ) -> Self {
        self.sdk = self.sdk.with_reader(reader);
        self.enabled = true;
        self
    }

    /// # Errors
    /// Returns an error if the resource limits are invalid.
    pub fn build(self) -> MetricResult<MetricsProvider> {
        for (field, value, maximum) in [
            (
                "metrics.limits.max_instruments",
                self.limits.max_instruments,
                4096,
            ),
            (
                "metrics.limits.max_series_per_instrument",
                self.limits.max_series_per_instrument,
                65536,
            ),
            (
                "metrics.limits.max_label_bytes",
                self.limits.max_label_bytes,
                4096,
            ),
            (
                "metrics.limits.max_total_series",
                self.limits.max_total_series,
                1_048_576,
            ),
            (
                "metrics.limits.max_exposition_bytes",
                self.limits.max_exposition_bytes,
                64 * 1024 * 1024,
            ),
        ] {
            if value == 0 || value > maximum {
                return Err(MetricError::config(
                    field,
                    MetricConfigProblem::OutOfRange {
                        min: 1,
                        max: maximum as u64,
                    },
                ));
            }
        }
        let limit = self.limits.max_series_per_instrument;
        let mut builder = self.sdk.with_view(move |_| {
            opentelemetry_sdk::metrics::Stream::builder()
                .with_cardinality_limit(limit)
                .build()
                .ok()
        });
        if let Some((namespace, version)) = self.profile {
            builder = builder.with_resource(
                Resource::builder_empty()
                    .with_attributes([
                        opentelemetry::KeyValue::new("service.namespace", namespace),
                        opentelemetry::KeyValue::new("aster.metrics.schema.version", version),
                    ])
                    .build(),
            );
        }
        let sdk = builder.build();
        let meter = sdk.meter_with_scope(
            opentelemetry::InstrumentationScope::builder("aster_forge")
                .with_version(crate::METRICS_PROFILE_VERSION)
                .with_schema_url("https://opentelemetry.io/schemas/1.44.0")
                .build(),
        );
        Ok(MetricsProvider {
            inner: Arc::new(ProviderInner {
                sdk,
                meter,
                enabled: self.enabled,
                closed: Arc::new(AtomicBool::new(false)),
                limits: self.limits,
                descriptors: Mutex::new(BTreeMap::new()),
                series_count: Arc::new(AtomicUsize::new(0)),
                observation_failures: Arc::new(AtomicU64::new(0)),
                collection_failures: AtomicU64::new(0),
                #[cfg(feature = "backend-prometheus")]
                registry: self.registry,
                #[cfg(feature = "otlp")]
                otlp_diagnostics: self.otlp_diagnostics,
                #[cfg(feature = "backend-prometheus")]
                gather_limit: Arc::new(Semaphore::new(2)),
                lifecycle_limit: Arc::new(Semaphore::new(1)),
                shutdown_result: Arc::new(Mutex::new(None)),
            }),
        })
    }
}

struct ProviderInner {
    sdk: SdkMeterProvider,
    meter: Meter,
    enabled: bool,
    closed: Arc<AtomicBool>,
    limits: MetricsLimits,
    descriptors: Mutex<BTreeMap<String, MetricDescriptor>>,
    series_count: Arc<AtomicUsize>,
    observation_failures: Arc<AtomicU64>,
    collection_failures: AtomicU64,
    #[cfg(feature = "backend-prometheus")]
    registry: Option<prometheus::Registry>,
    #[cfg(feature = "otlp")]
    otlp_diagnostics: Option<crate::OtlpExportDiagnostics>,
    #[cfg(feature = "backend-prometheus")]
    gather_limit: Arc<Semaphore>,
    lifecycle_limit: Arc<Semaphore>,
    shutdown_result: Arc<Mutex<Option<MetricResult<()>>>>,
}

/// Clones share one instance; instruments always remain bound to their original instance.
#[derive(Clone)]
pub struct MetricsProvider {
    inner: Arc<ProviderInner>,
}

impl MetricsProvider {
    /// Starts a builder with default limits and no exporter attached.
    #[must_use]
    pub fn builder() -> MetricsProviderBuilder {
        MetricsProviderBuilder {
            sdk: SdkMeterProvider::builder().with_resource(Resource::builder_empty().build()),
            limits: MetricsLimits::default(),
            profile: None,
            enabled: false,
            #[cfg(feature = "backend-prometheus")]
            registry: None,
            #[cfg(feature = "otlp")]
            otlp_diagnostics: None,
        }
    }

    /// Returns whether recording and export are active; always false after shutdown.
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.inner.enabled && !self.inner.closed.load(Ordering::Acquire)
    }

    /// Returns local push-export diagnostics without invoking the exporter.
    #[cfg(feature = "otlp")]
    #[must_use]
    pub fn otlp_diagnostics(&self) -> Option<crate::OtlpExportDiagnostics> {
        self.inner.otlp_diagnostics.clone()
    }

    /// Validate the complete batch and reserve every derived exposition name before
    /// constructing SDK instruments. Failure leaves this instance unchanged.
    /// # Errors
    /// Returns an error for a closed instance, invalid descriptors, duplicate names or instrument limits. The catalog is unchanged on failure.
    pub fn register_batch(
        &self,
        descriptors: &[MetricDescriptor],
    ) -> MetricResult<Vec<MetricHandle>> {
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(MetricError::Closed);
        }
        let mut catalog = self.inner.descriptors.lock();
        if catalog.len().saturating_add(descriptors.len()) > self.inner.limits.max_instruments {
            return Err(MetricError::InstrumentLimit);
        }
        let mut names = BTreeSet::new();
        let mut otel_names: BTreeSet<_> = catalog.keys().cloned().collect();
        for descriptor in catalog.values() {
            names.extend(exported_names(descriptor));
        }
        for descriptor in descriptors {
            validate(descriptor)?;
            if !otel_names.insert(metric_name(descriptor)) {
                return Err(MetricError::DuplicateRegistration);
            }
            for name in exported_names(descriptor) {
                if !names.insert(name) {
                    return Err(MetricError::DuplicateRegistration);
                }
            }
        }
        let handles = descriptors
            .iter()
            .map(|descriptor| {
                MetricHandle::new(
                    *descriptor,
                    &self.inner.meter,
                    ProviderShared {
                        enabled: self.inner.enabled,
                        closed: self.inner.closed.clone(),
                        limits: self.inner.limits.clone(),
                        series_count: self.inner.series_count.clone(),
                        failures: self.inner.observation_failures.clone(),
                    },
                )
            })
            .collect();
        for descriptor in descriptors {
            catalog.insert(metric_name(descriptor), *descriptor);
        }
        Ok(handles)
    }

    /// Number of observations rejected at the local safety boundary.
    #[must_use]
    pub fn observation_failures(&self) -> u64 {
        self.inner.observation_failures.load(Ordering::Relaxed)
    }

    pub(crate) fn record_collection_failure(&self) {
        self.inner
            .collection_failures
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn collection_failures(&self) -> u64 {
        self.inner.collection_failures.load(Ordering::Relaxed)
    }

    /// Snapshots the catalog of descriptors registered on this instance.
    #[must_use]
    pub fn descriptors(&self) -> Vec<MetricDescriptor> {
        self.inner.descriptors.lock().values().copied().collect()
    }

    /// Prometheus export is blocking work with retained concurrency permits. A
    /// timed-out caller cannot start unlimited gathers that are still running.
    #[cfg(feature = "backend-prometheus")]
    /// # Errors
    /// Returns an error for unavailable or closed providers, concurrent overload, timeout, encoding failure or oversized output.
    pub async fn export_prometheus(&self, timeout: Duration) -> MetricResult<String> {
        use prometheus::Encoder;
        let registry = self
            .inner
            .registry
            .clone()
            .ok_or(MetricError::Unavailable)?;
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(MetricError::Closed);
        }
        #[expect(
            clippy::map_err_ignore,
            reason = "`TryAcquireError` says only that no permit is free, which `Busy` says"
        )]
        let permit = self
            .inner
            .gather_limit
            .clone()
            .try_acquire_owned()
            .map_err(|_| MetricError::Busy)?;
        let max_bytes = self.inner.limits.max_exposition_bytes;
        let task = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut buffer = LimitedBuffer {
                bytes: Vec::new(),
                remaining: max_bytes,
            };
            #[expect(
                clippy::map_err_ignore,
                reason = "the encoder's error (or the exposition limit) names nothing beyond \
                          `Export`, and `MetricError` keeps no third-party error (R4)"
            )]
            prometheus::TextEncoder::new()
                .encode(&registry.gather(), &mut buffer)
                .map_err(|_| MetricError::Export)?;
            #[expect(
                clippy::map_err_ignore,
                reason = "`FromUtf8Error` holds the exposition bytes, which never go into an error"
            )]
            let text = String::from_utf8(buffer.bytes).map_err(|_| MetricError::Export)?;
            Ok::<_, MetricError>(text)
        });
        #[expect(
            clippy::map_err_ignore,
            reason = "`Elapsed` says only that the deadline passed, which `Timeout` says"
        )]
        let joined = tokio::time::timeout(timeout, task)
            .await
            .map_err(|_| MetricError::Timeout)?;
        #[expect(
            clippy::map_err_ignore,
            reason = "a `JoinError` is the blocking task's panic or cancellation, whose payload \
                      cannot become a source"
        )]
        let text = joined.map_err(|_| MetricError::Export)??;
        Ok(text)
    }

    /// Idempotent shutdown. If the caller times out, the job retains its permit;
    /// callers can poll the actual result with `shutdown_result`.
    ///
    /// # Errors
    /// Returns an error on concurrent lifecycle operations, timeout or SDK shutdown failure.
    pub async fn shutdown(&self, timeout: Duration) -> MetricResult<()> {
        let finished = self.inner.shutdown_result.lock().clone();
        if let Some(result) = finished {
            return result;
        }
        #[expect(
            clippy::map_err_ignore,
            reason = "`TryAcquireError` says only that no permit is free, which `Busy` says"
        )]
        let permit = self
            .inner
            .lifecycle_limit
            .clone()
            .try_acquire_owned()
            .map_err(|_| MetricError::Busy)?;
        self.inner.closed.store(true, Ordering::Release);
        let sdk = self.inner.sdk.clone();
        let result_slot = self.inner.shutdown_result.clone();
        let task = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            #[expect(
                clippy::map_err_ignore,
                reason = "the SDK's error carries its own message text, which never goes into an \
                          error (R1, R4)"
            )]
            let result = sdk
                .shutdown_with_timeout(timeout)
                .map_err(|_| MetricError::Shutdown);
            *result_slot.lock() = Some(result.clone());
            result
        });
        #[expect(
            clippy::map_err_ignore,
            reason = "`Elapsed` says only that the deadline passed, which `Timeout` says"
        )]
        let joined = tokio::time::timeout(timeout, task)
            .await
            .map_err(|_| MetricError::Timeout)?;
        #[expect(
            clippy::map_err_ignore,
            reason = "a `JoinError` is the blocking task's panic or cancellation, whose payload \
                      cannot become a source"
        )]
        joined.map_err(|_| MetricError::Shutdown)??;
        Ok(())
    }

    /// Returns the shutdown outcome once a shutdown has completed; `None` before that.
    #[must_use]
    pub fn shutdown_result(&self) -> Option<MetricResult<()>> {
        self.inner.shutdown_result.lock().clone()
    }

    /// # Errors
    /// Returns an error for closed providers, concurrent lifecycle operations, timeout or SDK export failure.
    pub async fn force_flush(&self, timeout: Duration) -> MetricResult<()> {
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(MetricError::Closed);
        }
        #[expect(
            clippy::map_err_ignore,
            reason = "`TryAcquireError` says only that no permit is free, which `Busy` says"
        )]
        let permit = self
            .inner
            .lifecycle_limit
            .clone()
            .try_acquire_owned()
            .map_err(|_| MetricError::Busy)?;
        let sdk = self.inner.sdk.clone();
        let task = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            sdk.force_flush()
        });
        #[expect(
            clippy::map_err_ignore,
            reason = "`Elapsed` says only that the deadline passed, which `Timeout` says"
        )]
        let joined = tokio::time::timeout(timeout, task)
            .await
            .map_err(|_| MetricError::Timeout)?;
        #[expect(
            clippy::map_err_ignore,
            reason = "a `JoinError` is the blocking task's panic or cancellation, whose payload \
                      cannot become a source"
        )]
        let flushed = joined.map_err(|_| MetricError::Export)?;
        #[expect(
            clippy::map_err_ignore,
            reason = "the SDK's error carries its own message text, which never goes into an error \
                      (R1, R4)"
        )]
        flushed.map_err(|_| MetricError::Export)?;
        Ok(())
    }
}

pub(crate) fn metric_name(descriptor: &MetricDescriptor) -> String {
    if descriptor.subsystem.is_empty() {
        descriptor.name.to_owned()
    } else {
        format!("{}.{}", descriptor.subsystem, descriptor.name)
    }
}

fn exported_names(descriptor: &MetricDescriptor) -> Vec<String> {
    let name = descriptor.prometheus_name();
    if descriptor.kind == MetricKind::Histogram {
        vec![
            name.clone(),
            format!("{name}_bucket"),
            format!("{name}_sum"),
            format!("{name}_count"),
        ]
    } else {
        vec![name]
    }
}

fn validate(descriptor: &MetricDescriptor) -> MetricResult<()> {
    let name = metric_name(descriptor);
    let valid_name = |value: &str| {
        value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
            && value.len() <= 255
            && value
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'.')
    };
    if descriptor.prometheus_name() == "target_info_ratio"
        || descriptor.prometheus_name() == "target_info"
        || !valid_name(&name)
        || descriptor.help.is_empty()
        || descriptor.labels.len() > 8
        || descriptor.unit.is_empty()
        || descriptor.unit.len() > 32
        || !descriptor.unit.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(MetricError::InvalidDescriptor);
    }
    let mut integer_labels = BTreeSet::new();
    if descriptor
        .integer_labels
        .iter()
        .any(|label| !descriptor.labels.contains(label) || !integer_labels.insert(label))
    {
        return Err(MetricError::InvalidDescriptor);
    }
    let mut labels = BTreeSet::new();
    for label in descriptor.labels {
        let exported = label.replace('.', "_");
        if !valid_name(label)
            || [
                "le",
                "job",
                "instance",
                "service_name",
                "service_version",
                "service_namespace",
                "service_instance_id",
                "deployment_environment_name",
                "aster_role",
                "aster_node_mode",
                "aster_metrics_schema_version",
            ]
            .contains(&exported.as_str())
            || !labels.insert(exported)
        {
            return Err(MetricError::InvalidDescriptor);
        }
    }
    if (descriptor.kind != MetricKind::Histogram && !descriptor.buckets.is_empty())
        || descriptor.buckets.len() > 64
        || descriptor
            .buckets
            .iter()
            .any(|value| !value.is_finite() || *value < 0.0)
        || !descriptor
            .buckets
            .is_sorted_by(|lower, upper| lower < upper)
    {
        return Err(MetricError::InvalidDescriptor);
    }
    Ok(())
}

#[cfg(feature = "backend-prometheus")]
struct LimitedBuffer {
    bytes: Vec<u8>,
    remaining: usize,
}

#[cfg(feature = "backend-prometheus")]
impl std::io::Write for LimitedBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.remaining {
            return Err(std::io::Error::other("exposition limit"));
        }
        self.bytes.extend_from_slice(bytes);
        // Checked against `remaining` above.
        self.remaining = self.remaining.saturating_sub(bytes.len());
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(all(test, feature = "backend-prometheus"))]
mod collection_tests {
    use super::*;
    use prometheus::core::Collector;
    use std::sync::{Condvar, Mutex as StdMutex};

    #[derive(Default)]
    struct Gate {
        released: StdMutex<bool>,
        ready: Condvar,
    }
    impl Gate {
        fn release(&self) {
            *self.released.lock().unwrap() = true;
            self.ready.notify_all();
        }
    }
    struct ReleaseOnDrop(Arc<Gate>);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            self.0.release();
        }
    }
    struct SlowCollector {
        gauge: prometheus::Gauge,
        gate: Arc<Gate>,
    }
    impl Collector for SlowCollector {
        fn desc(&self) -> Vec<&prometheus::core::Desc> {
            self.gauge.desc()
        }
        fn collect(&self) -> Vec<prometheus::proto::MetricFamily> {
            let mut released = self.gate.released.lock().unwrap();
            while !*released {
                released = self.gate.ready.wait(released).unwrap();
            }
            self.gauge.collect()
        }
    }

    #[tokio::test]
    async fn timed_out_gathers_keep_actual_work_credits_until_completion() {
        let provider = MetricsProvider::builder()
            .with_prometheus()
            .unwrap()
            .build()
            .unwrap();
        let gate = Arc::new(Gate::default());
        let _release = ReleaseOnDrop(gate.clone());
        provider
            .inner
            .registry
            .as_ref()
            .unwrap()
            .register(Box::new(SlowCollector {
                gauge: prometheus::Gauge::new("test_slow", "Slow test collector.").unwrap(),
                gate: gate.clone(),
            }))
            .unwrap();
        for _ in 0..2 {
            assert!(matches!(
                provider.export_prometheus(Duration::from_millis(10)).await,
                Err(MetricError::Timeout)
            ));
        }
        assert_eq!(provider.inner.gather_limit.available_permits(), 0);
        assert!(matches!(
            provider.export_prometheus(Duration::from_secs(1)).await,
            Err(MetricError::Busy)
        ));
        gate.release();
        tokio::time::timeout(Duration::from_secs(1), async {
            while provider.inner.gather_limit.available_permits() != 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(
            provider
                .export_prometheus(Duration::from_secs(1))
                .await
                .unwrap()
                .contains("test_slow")
        );
        provider.shutdown(Duration::from_secs(1)).await.unwrap();
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    use opentelemetry_sdk::{
        error::OTelSdkResult,
        metrics::{
            InstrumentKind, Pipeline, Temporality, data::ResourceMetrics, reader::MetricReader,
        },
    };
    use std::sync::{Condvar, Mutex as StdMutex, Weak};

    #[derive(Debug, Default)]
    struct Gate(StdMutex<bool>, Condvar);
    impl Gate {
        fn wait(&self) {
            let mut released = self.0.lock().unwrap();
            while !*released {
                released = self.1.wait(released).unwrap();
            }
        }
        fn release(&self) {
            *self.0.lock().unwrap() = true;
            self.1.notify_all();
        }
    }
    struct ReleaseOnDrop(Arc<Gate>, Arc<Gate>);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            self.0.release();
            self.1.release();
        }
    }
    #[derive(Debug)]
    struct SlowReader {
        flush: Arc<Gate>,
        stop: Arc<Gate>,
    }
    impl MetricReader for SlowReader {
        fn register_pipeline(&self, _: Weak<Pipeline>) {}
        fn collect(&self, _: &mut ResourceMetrics) -> OTelSdkResult {
            Ok(())
        }
        fn force_flush(&self) -> OTelSdkResult {
            self.flush.wait();
            Ok(())
        }
        fn shutdown_with_timeout(&self, _: Duration) -> OTelSdkResult {
            self.stop.wait();
            Ok(())
        }
        fn temporality(&self, _: InstrumentKind) -> Temporality {
            Temporality::Cumulative
        }
    }
    #[tokio::test]
    async fn lifecycle_timeouts_retain_work_permit_and_report_actual_shutdown_completion() {
        let flush = Arc::new(Gate::default());
        let stop = Arc::new(Gate::default());
        let _release = ReleaseOnDrop(flush.clone(), stop.clone());
        let provider = MetricsProvider::builder()
            .with_reader(SlowReader {
                flush: flush.clone(),
                stop: stop.clone(),
            })
            .build()
            .unwrap();
        let handle = provider
            .register_batch(&[MetricDescriptor::counter("test", "events", "Events.", &[])])
            .unwrap()
            .remove(0);
        let counter = crate::ProductCounter::from_handle(handle).unwrap();
        assert!(matches!(
            provider.force_flush(Duration::from_millis(10)).await,
            Err(MetricError::Timeout)
        ));
        assert!(matches!(
            provider.force_flush(Duration::from_secs(1)).await,
            Err(MetricError::Busy)
        ));
        assert!(matches!(
            provider.shutdown(Duration::from_secs(1)).await,
            Err(MetricError::Busy)
        ));
        assert!(
            counter.bind(&[]).try_inc(1).is_ok(),
            "busy shutdown must not close the provider"
        );
        flush.release();
        tokio::time::timeout(Duration::from_secs(1), async {
            while provider.inner.lifecycle_limit.available_permits() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(matches!(
            provider.shutdown(Duration::from_millis(10)).await,
            Err(MetricError::Timeout)
        ));
        assert!(provider.shutdown_result().is_none());
        assert!(matches!(
            counter.bind(&[]).try_inc(1),
            Err(MetricError::Closed)
        ));
        assert!(matches!(
            provider.shutdown(Duration::from_secs(1)).await,
            Err(MetricError::Busy)
        ));
        stop.release();
        tokio::time::timeout(Duration::from_secs(1), async {
            while provider.shutdown_result().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(matches!(provider.shutdown_result(), Some(Ok(()))));
        assert!(matches!(
            provider.shutdown(Duration::from_secs(1)).await,
            Ok(())
        ));
    }
}
