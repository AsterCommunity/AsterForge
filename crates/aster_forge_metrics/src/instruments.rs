//! Exporter-independent typed instruments. Handles carry their instance ownership.

use crate::{MetricDescriptor, MetricKind, MetricsLimits, provider::metric_name};
use aster_forge_config::ConfigCoreError;
use hashbrown::HashMap;
use opentelemetry::{
    KeyValue,
    metrics::{Counter, Histogram, Meter, UpDownCounter},
};
use parking_lot::Mutex;

mod bound;
use bound::Resolved;
pub use bound::{
    BoundCounter, BoundGauge, BoundHistogram, BoundSnapshotCounter, BoundSnapshotUpDownCounter,
    BoundUpDownCounter,
};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};

/// Stable metric failure classifications. Built-in configuration diagnostics identify fields
/// and constraints without their values; custom sources must also redact credentials.
///
/// Not `PartialEq`: [`Self::Config`] holds the configuration error as its source. Match on the
/// variants instead.
#[derive(Clone, Debug, thiserror::Error)]
pub enum MetricError {
    /// Provider construction parameters are invalid (limits, profile references, or exporter
    /// settings). `field` names the setting; the value is never shown.
    #[error("invalid metrics configuration {field}: {problem}")]
    InvalidConfiguration {
        /// The setting (`metrics.limits.max_instruments`, `observability.otlp_metrics.endpoint`).
        field: &'static str,
        /// Why it was refused.
        problem: MetricConfigProblem,
    },
    /// The observability configuration or metrics identity failed its own validation
    /// (`ValidatableConfig`); the configuration error is the source.
    #[error("the metrics configuration is invalid")]
    Config(#[source] Arc<ConfigCoreError>),
    /// Metric descriptor fails validation (name, unit, buckets, or label schema).
    #[error("invalid metric descriptor")]
    InvalidDescriptor,
    /// A different schema is already registered under this metric name.
    #[error("duplicate metric registration")]
    DuplicateRegistration,
    /// The provider reached its configured instrument limit.
    #[error("metric instrument limit reached")]
    InstrumentLimit,
    /// The per-instrument or provider-wide series budget is exhausted.
    #[error("metric series limit reached")]
    SeriesLimit,
    /// Label values do not match the descriptor schema (count, byte size, or integer parse).
    #[error("invalid metric labels")]
    InvalidLabels,
    /// The operation does not match the instrument kind of the handle or series.
    #[error("wrong metric kind")]
    WrongKind,
    /// The observation is non-finite, or negative where forbidden.
    #[error("invalid metric value")]
    InvalidValue,
    /// The meter provider or exporter failed to initialize.
    #[error("metrics initialization failed")]
    Initialization,
    /// The configuration requires TLS (an `https` OTLP endpoint), but `aster_forge_http` was built
    /// without a TLS backend; the source names the feature to enable.
    #[error("the metrics configuration requires TLS, which this build lacks")]
    Tls(#[source] aster_forge_tls::TlsNotCompiled),
    /// No exporter is attached for the requested operation.
    #[error("metrics exporter is unavailable")]
    Unavailable,
    /// Another export or shutdown operation is already in flight.
    #[error("metrics operation is busy")]
    Busy,
    /// The export or shutdown did not complete within its deadline.
    #[error("metrics operation timed out")]
    Timeout,
    /// The exporter failed to collect, encode, or deliver metric data.
    #[error("metrics export failed")]
    Export,
    /// The provider or handle was already shut down.
    #[error("metrics provider is closed")]
    Closed,
    /// The exporter failed to shut down cleanly.
    #[error("metrics shutdown failed")]
    Shutdown,
}

impl MetricError {
    pub(crate) const fn config(field: &'static str, problem: MetricConfigProblem) -> Self {
        Self::InvalidConfiguration { field, problem }
    }
}

/// Why a metrics setting was refused ([`MetricError::InvalidConfiguration`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetricConfigProblem {
    /// The value is empty.
    Empty,
    /// The value is longer than allowed.
    TooLong {
        /// The maximum length in bytes.
        max_bytes: usize,
    },
    /// The value contains a control character.
    ContainsControl,
    /// The number is outside its range.
    OutOfRange {
        /// The minimum.
        min: u64,
        /// The maximum.
        max: u64,
    },
    /// The export interval is not between 1 second and 1 hour.
    IntervalOutOfRange,
    /// The export timeout is zero, longer than 60 seconds, or longer than the interval.
    InvalidTimeout,
    /// The value is not an absolute URL.
    NotUrl,
    /// The URL's scheme is neither `http` nor `https`.
    NotHttpScheme,
    /// The URL has no host, or has credentials, a query or a fragment.
    NotPlainEndpoint,
    /// There are more entries than allowed.
    TooMany {
        /// The maximum number of entries.
        max: usize,
    },
    /// A header name is not a valid HTTP header name.
    InvalidHeaderName,
    /// A header is reserved by the exporter, longer than 4096 bytes, or not a valid value.
    InvalidHeader,
    /// The exporter is already configured on this builder.
    AlreadyConfigured,
    /// The setting requires a Cargo feature this build lacks.
    FeatureNotCompiled {
        /// The feature to enable.
        feature: &'static str,
    },
}

impl std::fmt::Display for MetricConfigProblem {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => formatter.write_str("must not be empty"),
            Self::TooLong { max_bytes } => write!(formatter, "must be at most {max_bytes} bytes"),
            Self::ContainsControl => formatter.write_str("must not contain control characters"),
            Self::OutOfRange { min, max } => write!(formatter, "must be between {min} and {max}"),
            Self::IntervalOutOfRange => formatter.write_str("must be between 1 second and 1 hour"),
            Self::InvalidTimeout => formatter
                .write_str("must be positive, at most 60 seconds, and not exceed the interval"),
            Self::NotUrl => formatter.write_str("must be an absolute URL"),
            Self::NotHttpScheme => formatter.write_str("must use http or https"),
            Self::NotPlainEndpoint => {
                formatter.write_str("must have a host and no credentials, query or fragment")
            }
            Self::TooMany { max } => write!(formatter, "must have at most {max} entries"),
            Self::InvalidHeaderName => formatter.write_str("has an invalid header name"),
            Self::InvalidHeader => {
                formatter.write_str("has a reserved, oversized or invalid header")
            }
            Self::AlreadyConfigured => formatter.write_str("is already configured"),
            Self::FeatureNotCompiled { feature } => {
                write!(formatter, "requires the {feature} feature")
            }
        }
    }
}

/// Result alias for metric operations; failures are typed [`MetricError`].
pub type MetricResult<T> = std::result::Result<T, MetricError>;

enum Instrument {
    Counter(Counter<u64>),
    UpDownCounter(UpDownCounter<i64>),
    Snapshot,
    Gauge,
    Histogram(Histogram<f64>),
}
enum BoundInstrument {
    Counter(opentelemetry::metrics::BoundCounter<u64>),
    UpDownCounter(opentelemetry::metrics::BoundUpDownCounter<i64>),
    Snapshot,
    Gauge,
    Histogram(opentelemetry::metrics::BoundHistogram<f64>),
}
/// One resolved series: the bound OpenTelemetry instrument where one records directly, or the
/// atomic value the observable callback publishes (a gauge's or snapshot's current value).
/// Recording into a bound series is lock-free: the series table's mutex is taken to resolve
/// labels, never to record.
struct Series {
    instrument: BoundInstrument,
    attributes: Vec<KeyValue>,
    /// The current value as `f64` bits for the kinds that keep one (a gauge and an observable
    /// snapshot); `0.0` for counters and histograms.
    value: AtomicU64,
    /// Whether a gauge or observable snapshot was set at least once; only the collection callback
    /// reads it.
    sampled: AtomicBool,
}

impl Series {
    /// Sets an observable snapshot's value; a cumulative snapshot refuses to decrease.
    fn set_snapshot(&self, value: f64, kind: SnapshotKind) -> MetricResult<()> {
        let bits = value.to_bits();
        let mut current = self.value.load(Ordering::Acquire);
        loop {
            if kind == SnapshotKind::Cumulative && value < f64::from_bits(current) {
                return Err(MetricError::InvalidValue);
            }
            match self.value.compare_exchange_weak(
                current,
                bits,
                Ordering::Release,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
        self.sampled.store(true, Ordering::Release);
        Ok(())
    }

    /// Applies a gauge update (`set` replaces, `add` accumulates) to the atomic value; the
    /// collection callback reads this atomic, so there is no separate SDK gauge to converge.
    fn update_gauge(&self, update: GaugeUpdate, value: f64) -> MetricResult<()> {
        if !matches!(self.instrument, BoundInstrument::Gauge) {
            return Err(MetricError::WrongKind);
        }
        match update {
            GaugeUpdate::Set => {
                self.value.store(value.to_bits(), Ordering::Release);
            }
            GaugeUpdate::Add => {
                let mut current = f64::from_bits(self.value.load(Ordering::Acquire));
                loop {
                    let next = current + value;
                    if !next.is_finite() {
                        return Err(MetricError::InvalidValue);
                    }
                    match self.value.compare_exchange_weak(
                        current.to_bits(),
                        next.to_bits(),
                        Ordering::Release,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => break,
                        Err(actual) => current = f64::from_bits(actual),
                    }
                }
            }
        }
        self.sampled.store(true, Ordering::Release);
        Ok(())
    }
}
struct HandleInner {
    descriptor: MetricDescriptor,
    /// Per label, whether it is an integer label: the parsed-value keying a series uses.
    integer_labels_flags: Box<[bool]>,
    instrument: Instrument,
    enabled: bool,
    closed: Arc<AtomicBool>,
    limits: MetricsLimits,
    series_count: Arc<AtomicUsize>,
    series: Arc<Mutex<HashMap<Vec<String>, Arc<Series>>>>,
    failures: Arc<AtomicU64>,
}

/// Cloneable handle to one registered instrument.
///
/// Clones share series state, limits, and the provider lifecycle; kind-checked wrappers such as
/// [`ProductCounter`] expose the recording API on top of it.
#[derive(Clone)]
pub struct MetricHandle {
    inner: Arc<HandleInner>,
}

/// Whether a gauge update replaces the value or adds to it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum GaugeUpdate {
    Set,
    Add,
}

/// What every handle of one provider shares: its switch, its closed flag, its limits and its
/// counters.
pub(crate) struct ProviderShared {
    pub(crate) enabled: bool,
    pub(crate) closed: Arc<AtomicBool>,
    pub(crate) limits: MetricsLimits,
    pub(crate) series_count: Arc<AtomicUsize>,
    pub(crate) failures: Arc<AtomicU64>,
}

/// Builds the collection callback shared by the observable instruments (gauges and snapshots):
/// each series set at least once is observed at its atomic's current value.
fn observe(
    state: Arc<Mutex<HashMap<Vec<String>, Arc<Series>>>>,
) -> impl Fn(&dyn opentelemetry::metrics::AsyncInstrument<f64>) + Send + Sync + 'static {
    move |observer: &dyn opentelemetry::metrics::AsyncInstrument<f64>| {
        for series in state.lock().values() {
            if series.sampled.load(Ordering::Acquire) {
                let value = f64::from_bits(series.value.load(Ordering::Acquire));
                observer.observe(value, &series.attributes);
            }
        }
    }
}

impl MetricHandle {
    pub(crate) fn new(descriptor: MetricDescriptor, meter: &Meter, shared: ProviderShared) -> Self {
        let ProviderShared {
            enabled,
            closed,
            limits,
            series_count,
            failures,
        } = shared;
        let name = metric_name(&descriptor);
        let snapshots: Arc<Mutex<HashMap<Vec<String>, Arc<Series>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let instrument = match descriptor.kind {
            MetricKind::UpDownCounter => Instrument::UpDownCounter(
                meter
                    .i64_up_down_counter(name)
                    .with_description(descriptor.help)
                    .with_unit(descriptor.unit)
                    .build(),
            ),
            MetricKind::Gauge => {
                meter
                    .f64_observable_gauge(name)
                    .with_description(descriptor.help)
                    .with_unit(descriptor.unit)
                    .with_callback(observe(snapshots.clone()))
                    .build();
                Instrument::Gauge
            }
            MetricKind::ObservableCounter => {
                meter
                    .f64_observable_counter(name)
                    .with_description(descriptor.help)
                    .with_unit(descriptor.unit)
                    .with_callback(observe(snapshots.clone()))
                    .build();
                Instrument::Snapshot
            }
            MetricKind::ObservableUpDownCounter => {
                meter
                    .f64_observable_up_down_counter(name)
                    .with_description(descriptor.help)
                    .with_unit(descriptor.unit)
                    .with_callback(observe(snapshots.clone()))
                    .build();
                Instrument::Snapshot
            }
            MetricKind::Counter => Instrument::Counter(
                meter
                    .u64_counter(name)
                    .with_description(descriptor.help)
                    .with_unit(descriptor.unit)
                    .build(),
            ),
            MetricKind::Histogram => {
                let builder = meter
                    .f64_histogram(name)
                    .with_description(descriptor.help)
                    .with_unit(descriptor.unit);
                Instrument::Histogram(if descriptor.buckets.is_empty() {
                    builder.build()
                } else {
                    builder.with_boundaries(descriptor.buckets.to_vec()).build()
                })
            }
        };
        let integer_labels_flags = descriptor
            .labels
            .iter()
            .map(|label| descriptor.integer_labels.contains(label))
            .collect();
        Self {
            inner: Arc::new(HandleInner {
                descriptor,
                integer_labels_flags,
                instrument,
                enabled,
                closed,
                limits,
                series_count,
                series: snapshots,
                failures,
            }),
        }
    }

    /// Returns the instrument kind registered for this handle.
    #[must_use]
    pub fn kind(&self) -> MetricKind {
        self.inner.descriptor.kind
    }

    fn active(&self) -> MetricResult<bool> {
        if self.inner.closed.load(Ordering::Acquire) {
            Err(MetricError::Closed)
        } else {
            Ok(self.inner.enabled)
        }
    }

    fn series(&self, labels: &[&str]) -> MetricResult<Arc<Series>> {
        if labels.len() != self.inner.descriptor.labels.len() {
            return Err(MetricError::InvalidLabels);
        }
        let mut normal = Vec::with_capacity(labels.len());
        let mut attributes = Vec::with_capacity(labels.len());
        for ((key, &label), integer) in self
            .inner
            .descriptor
            .labels
            .iter()
            .zip(labels)
            .zip(self.inner.integer_labels_flags.iter().copied())
        {
            if integer {
                // An integer label is keyed by its parsed value, so equivalent spellings
                // (`"200"` and `"0200"`) resolve to the same series and export attributes;
                // the byte cap bounds the spelling that is parsed. An empty label stays absent
                // in the export, as for every other label, and is keyed by the empty spelling,
                // never as a parsed zero.
                if label.len() > self.inner.limits.max_label_bytes {
                    return Err(MetricError::InvalidLabels);
                }
                if label.is_empty() {
                    normal.push(String::new());
                } else {
                    #[expect(
                        clippy::map_err_ignore,
                        reason = "a label that is no integer is `InvalidLabels` without its value \
                                  (R1)"
                    )]
                    let parsed = label
                        .parse::<i64>()
                        .map_err(|_| MetricError::InvalidLabels)?;
                    normal.push(parsed.to_string());
                    attributes.push(KeyValue::new(*key, parsed));
                }
            } else {
                if label.len() > self.inner.limits.max_label_bytes {
                    return Err(MetricError::InvalidLabels);
                }
                normal.push((*label).to_owned());
                if !label.is_empty() {
                    attributes.push(KeyValue::new(*key, (*label).to_owned()));
                }
            }
        }
        let mut series = self.inner.series.lock();
        if let Some(value) = series.get(&normal) {
            return Ok(value.clone());
        }
        if series.len() >= self.inner.limits.max_series_per_instrument {
            return Err(MetricError::SeriesLimit);
        }
        #[expect(
            clippy::map_err_ignore,
            reason = "`try_update` fails with the unchanged count, not a cause"
        )]
        self.inner
            .series_count
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                (current < self.inner.limits.max_total_series).then_some(current.saturating_add(1))
            })
            .map_err(|_| MetricError::SeriesLimit)?;
        let instrument = match &self.inner.instrument {
            Instrument::Counter(counter) => BoundInstrument::Counter(counter.bind(&attributes)),
            Instrument::UpDownCounter(counter) => {
                BoundInstrument::UpDownCounter(counter.bind(&attributes))
            }
            Instrument::Snapshot => BoundInstrument::Snapshot,
            Instrument::Gauge => BoundInstrument::Gauge,
            Instrument::Histogram(histogram) => {
                BoundInstrument::Histogram(histogram.bind(&attributes))
            }
        };
        let value = Arc::new(Series {
            instrument,
            attributes,
            value: AtomicU64::new(0_f64.to_bits()),
            sampled: AtomicBool::new(false),
        });
        series.insert(normal, value.clone());
        Ok(value)
    }
}

/// Typed monotonic counter recording unsigned cumulative additions.
#[derive(Clone)]
pub struct ProductCounter {
    handle: MetricHandle,
}
/// Typed gauge recording absolute values or signed deltas as `f64`.
#[derive(Clone)]
pub struct ProductGauge {
    handle: MetricHandle,
}
/// Typed histogram recording non-negative `f64` observations into the descriptor buckets.
#[derive(Clone)]
pub struct ProductHistogram {
    handle: MetricHandle,
}

macro_rules! typed {
    ($name:ident, $kind:ident) => {
        impl $name {
            /// # Errors
            /// Returns `WrongKind` if the handle is not the requested instrument kind.
            pub fn from_handle(handle: MetricHandle) -> MetricResult<Self> {
                if handle.kind() != MetricKind::$kind {
                    return Err(MetricError::WrongKind);
                }
                Ok(Self { handle })
            }
        }
    };
}
typed!(ProductCounter, Counter);
typed!(ProductGauge, Gauge);
typed!(ProductHistogram, Histogram);
typed!(ProductUpDownCounter, UpDownCounter);
typed!(ProductSnapshotCounter, ObservableCounter);
typed!(ProductSnapshotUpDownCounter, ObservableUpDownCounter);

/// Typed up-down counter recording signed `i64` deltas.
#[derive(Clone)]
pub struct ProductUpDownCounter {
    handle: MetricHandle,
}
/// Observable monotonic snapshot whose cumulative value must never decrease.
#[derive(Clone)]
pub struct ProductSnapshotCounter {
    handle: MetricHandle,
}
/// Observable up-down snapshot whose value may decrease between observations.
#[derive(Clone)]
pub struct ProductSnapshotUpDownCounter {
    handle: MetricHandle,
}
impl ProductUpDownCounter {
    /// Binds this counter to the series `labels` names, resolving (or creating) it once: the one
    /// way to record. The returned handle records with no series lookup and no lock; bind once
    /// per fixed label set and clone the handle across threads, or bind per call for a label set
    /// that changes (the resolution then takes the series table once per call, as recording
    /// always did). On a disabled (noop) instance nothing is validated or allocated.
    ///
    /// `bind` never fails: a refused resolution (invalid labels, series limit, closed provider)
    /// is kept on the handle and surfaces on its `try_*` methods, or is counted as a provider
    /// observation failure by its `add`.
    #[must_use]
    pub fn bind(&self, labels: &[&str]) -> BoundUpDownCounter {
        BoundUpDownCounter {
            resolved: Resolved::bind(&self.handle, labels),
        }
    }
}
/// Whether a snapshot instrument publishes a cumulative total, which never goes below zero or
/// back, or a level that moves either way.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SnapshotKind {
    Cumulative,
    Level,
}

macro_rules! snapshot {
    ($ty:ident, $bound:ident, $kind:expr) => {
        impl $ty {
            /// Binds this snapshot to the series `labels` names, resolving (or creating) it once:
            /// the one way to record. The returned handle records with no series lookup and no
            /// lock; bind once per fixed label set and clone the handle across threads, or bind
            /// per call for a label set that changes. On a disabled (noop) instance nothing is
            /// validated or allocated.
            ///
            /// `bind` never fails: a refused resolution (invalid labels, series limit, closed
            /// provider) is kept on the handle and surfaces on its `try_set`, or is counted as a
            /// provider observation failure by its `set`.
            #[must_use]
            pub fn bind(&self, labels: &[&str]) -> $bound {
                $bound {
                    resolved: Resolved::bind(&self.handle, labels),
                }
            }
        }
    };
}
snapshot!(
    ProductSnapshotCounter,
    BoundSnapshotCounter,
    SnapshotKind::Cumulative
);
snapshot!(
    ProductSnapshotUpDownCounter,
    BoundSnapshotUpDownCounter,
    SnapshotKind::Level
);

impl ProductCounter {
    /// Binds this counter to the series `labels` names, resolving (or creating) it once: the one
    /// way to record. The returned handle records with no series lookup and no lock; bind once
    /// per fixed label set and clone the handle across threads, or bind per call for a label set
    /// that changes (the resolution then takes the series table once per call, as recording
    /// always did). On a disabled (noop) instance nothing is validated or allocated.
    ///
    /// `bind` never fails: a refused resolution (invalid labels, series limit, closed provider)
    /// is kept on the handle and surfaces on its `try_inc`, or is counted as a provider
    /// observation failure by its `inc`.
    #[must_use]
    pub fn bind(&self, labels: &[&str]) -> BoundCounter {
        BoundCounter {
            resolved: Resolved::bind(&self.handle, labels),
        }
    }
}

impl ProductGauge {
    /// Binds this gauge to the series `labels` names, resolving (or creating) it once: the one
    /// way to record. The returned handle records with no series lookup and no lock; bind once
    /// per fixed label set and clone the handle across threads, or bind per call for a label set
    /// that changes (the resolution then takes the series table once per call, as recording
    /// always did). On a disabled (noop) instance nothing is validated or allocated.
    ///
    /// `bind` never fails: a refused resolution (invalid labels, series limit, closed provider)
    /// is kept on the handle and surfaces on its `try_set`/`try_add`, or is counted as a provider
    /// observation failure by its `set`/`add`.
    #[must_use]
    pub fn bind(&self, labels: &[&str]) -> BoundGauge {
        BoundGauge {
            resolved: Resolved::bind(&self.handle, labels),
        }
    }
}

impl ProductHistogram {
    /// Binds this histogram to the series `labels` names, resolving (or creating) it once: the
    /// one way to record. The returned handle records with no series lookup and no lock; bind
    /// once per fixed label set and clone the handle across threads, or bind per call for a
    /// label set that changes (the resolution then takes the series table once per call, as
    /// recording always did). On a disabled (noop) instance nothing is validated or allocated.
    ///
    /// `bind` never fails: a refused resolution (invalid labels, series limit, closed provider)
    /// is kept on the handle and surfaces on its `try_observe`, or is counted as a provider
    /// observation failure by its `observe`.
    #[must_use]
    pub fn bind(&self, labels: &[&str]) -> BoundHistogram {
        BoundHistogram {
            resolved: Resolved::bind(&self.handle, labels),
        }
    }
}

impl MetricHandle {
    fn diagnose(&self, result: MetricResult<()>) {
        if let Err(error) = result {
            self.inner.failures.fetch_add(1, Ordering::Relaxed);
            aster_forge_logging::debug!(
                error = &error as &dyn std::error::Error,
                "metric observation skipped"
            );
        }
    }
}

/// Declare one typed schema and register it atomically against an explicit provider.
#[macro_export]
macro_rules! product_metrics {
    ($(#[$meta:meta])* $vis:vis struct $name:ident {
        $($(#[$field_meta:meta])* $field:ident : $kind:ident ($($args:expr),* $(,)? ) $(.$modifier:ident($argument:expr))*),* $(,)?
    }) => {
        $(#[$meta])*
        $vis struct $name { $($(#[$field_meta])* pub $field: $crate::product_metrics!(@type $kind),)* }
        impl $name {
            /// Registers this complete schema atomically on one instance.
            ///
            /// # Errors
            /// Returns a registration error without changing the catalog when any descriptor is rejected.
            pub fn register(provider: &$crate::MetricsProvider) -> $crate::MetricResult<Self> {
                let descriptors = [$($(#[$field_meta])* $crate::MetricDescriptor::$kind($($args),*)$(.$modifier($argument))*),*];
                let mut handles = provider.register_batch(&descriptors)?.into_iter();
                Ok(Self { $($(#[$field_meta])* $field: <$crate::product_metrics!(@type $kind)>::from_handle(
                    handles.next().ok_or($crate::MetricError::InvalidDescriptor)?
                )?,)* })
            }
        }
    };
    (@type counter) => { $crate::ProductCounter };
    (@type gauge) => { $crate::ProductGauge };
    (@type up_down_counter) => { $crate::ProductUpDownCounter };
    (@type observable_counter) => { $crate::ProductSnapshotCounter };
    (@type observable_up_down_counter) => { $crate::ProductSnapshotUpDownCounter };
    (@type histogram) => { $crate::ProductHistogram };
    (@type histogram_with_buckets) => { $crate::ProductHistogram };
}
