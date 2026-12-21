//! Exporter-independent typed instruments. Handles carry their instance ownership.

use crate::{MetricDescriptor, MetricKind, MetricsLimits, provider::metric_name};
use aster_forge_config::ConfigCoreError;
use hashbrown::{Equivalent, HashMap};
use opentelemetry::{
    KeyValue,
    metrics::{Counter, Gauge, Histogram, Meter, UpDownCounter},
};
use parking_lot::Mutex;
use std::{
    hash::{Hash, Hasher},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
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

/// Borrow the caller's labels for cache lookup; allocate only for new series.
struct BorrowedLabels<'a>(&'a [&'a str]);
impl Hash for BorrowedLabels<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}
impl Equivalent<Vec<String>> for BorrowedLabels<'_> {
    fn equivalent(&self, key: &Vec<String>) -> bool {
        self.0.len() == key.len() && self.0.iter().zip(key).all(|(left, right)| *left == right)
    }
}

enum Instrument {
    Counter(Counter<u64>),
    UpDownCounter(UpDownCounter<i64>),
    Snapshot,
    Gauge(Gauge<f64>),
    Histogram(Histogram<f64>),
}
enum BoundInstrument {
    Counter(opentelemetry::metrics::BoundCounter<u64>),
    UpDownCounter(opentelemetry::metrics::BoundUpDownCounter<i64>),
    Snapshot,
    Gauge(opentelemetry::metrics::BoundGauge<f64>),
    Histogram(opentelemetry::metrics::BoundHistogram<f64>),
}
/// One resolved series: the bound OpenTelemetry instrument plus the state the instruments keep on this
/// side (a gauge's or snapshot's current value). Recording into a bound series is lock-free: the
/// series table's mutex is taken to resolve labels, never to record.
struct Series {
    instrument: BoundInstrument,
    attributes: Vec<KeyValue>,
    /// The current value as `f64` bits for the kinds that keep one (a synchronous gauge and an
    /// observable snapshot); `0.0` for counters and histograms.
    value: AtomicU64,
    /// Whether an observable snapshot was set at least once; only the snapshot callback reads it.
    sampled: AtomicBool,
}

impl Series {
    /// Sets an observable snapshot's value; a cumulative snapshot refuses to decrease.
    fn set_snapshot(&self, value: f64, kind: SnapshotKind) -> MetricResult<()> {
        let bits = value.to_bits();
        let mut current = self.value.load(Ordering::Relaxed);
        loop {
            if kind == SnapshotKind::Cumulative && value < f64::from_bits(current) {
                return Err(MetricError::InvalidValue);
            }
            match self.value.compare_exchange_weak(
                current,
                bits,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
        self.sampled.store(true, Ordering::Release);
        Ok(())
    }

    /// Applies a synchronous gauge update (`set` replaces, `add` accumulates) to the atomic value
    /// and keeps the SDK's bound gauge publishing the newest value.
    fn update_gauge(&self, update: GaugeUpdate, value: f64) -> MetricResult<()> {
        let BoundInstrument::Gauge(gauge) = &self.instrument else {
            return Err(MetricError::WrongKind);
        };
        match update {
            GaugeUpdate::Set => {
                self.value.store(value.to_bits(), Ordering::Relaxed);
                record_gauge(gauge, &self.value, value);
                Ok(())
            }
            GaugeUpdate::Add => {
                let mut current = f64::from_bits(self.value.load(Ordering::Relaxed));
                loop {
                    let next = current + value;
                    if !next.is_finite() {
                        return Err(MetricError::InvalidValue);
                    }
                    match self.value.compare_exchange_weak(
                        current.to_bits(),
                        next.to_bits(),
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => {
                            record_gauge(gauge, &self.value, next);
                            return Ok(());
                        }
                        Err(actual) => current = f64::from_bits(actual),
                    }
                }
            }
        }
    }
}

/// Records `latest` to the bound SDK gauge and repeats while the atomic value moved, so a
/// concurrent `set` or `add` that linearized later is never overwritten by an older absolute
/// value.
fn record_gauge(
    gauge: &opentelemetry::metrics::BoundGauge<f64>,
    value: &AtomicU64,
    mut latest: f64,
) {
    loop {
        gauge.record(latest);
        let current = value.load(Ordering::Relaxed);
        if current == latest.to_bits() {
            return;
        }
        latest = f64::from_bits(current);
    }
}
struct HandleInner {
    descriptor: MetricDescriptor,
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
            MetricKind::ObservableCounter | MetricKind::ObservableUpDownCounter => {
                let state = snapshots.clone();
                let callback = move |observer: &dyn opentelemetry::metrics::AsyncInstrument<f64>| {
                    for series in state.lock().values() {
                        if series.sampled.load(Ordering::Acquire) {
                            let value = f64::from_bits(series.value.load(Ordering::Relaxed));
                            observer.observe(value, &series.attributes);
                        }
                    }
                };
                if descriptor.kind == MetricKind::ObservableCounter {
                    meter
                        .f64_observable_counter(name)
                        .with_description(descriptor.help)
                        .with_unit(descriptor.unit)
                        .with_callback(callback)
                        .build();
                } else {
                    meter
                        .f64_observable_up_down_counter(name)
                        .with_description(descriptor.help)
                        .with_unit(descriptor.unit)
                        .with_callback(callback)
                        .build();
                }
                Instrument::Snapshot
            }
            MetricKind::Counter => Instrument::Counter(
                meter
                    .u64_counter(name)
                    .with_description(descriptor.help)
                    .with_unit(descriptor.unit)
                    .build(),
            ),
            MetricKind::Gauge => Instrument::Gauge(
                meter
                    .f64_gauge(name)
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
        Self {
            inner: Arc::new(HandleInner {
                descriptor,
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
        if labels.len() != self.inner.descriptor.labels.len()
            || labels
                .iter()
                .any(|label| label.len() > self.inner.limits.max_label_bytes)
        {
            return Err(MetricError::InvalidLabels);
        }
        let mut series = self.inner.series.lock();
        if let Some(value) = series.get(&BorrowedLabels(labels)) {
            return Ok(value.clone());
        }
        if series.len() >= self.inner.limits.max_series_per_instrument {
            return Err(MetricError::SeriesLimit);
        }
        let attributes: Vec<KeyValue> = self
            .inner
            .descriptor
            .labels
            .iter()
            .zip(labels)
            .filter(|(_, value)| !value.is_empty())
            .map(|(key, value)| {
                if self.inner.descriptor.integer_labels.contains(key) {
                    #[expect(
                        clippy::map_err_ignore,
                        reason = "a label that is no integer is `InvalidLabels` without its value \
                                  (R1)"
                    )]
                    let value = value
                        .parse::<i64>()
                        .map_err(|_| MetricError::InvalidLabels)?;
                    Ok(KeyValue::new(*key, value))
                } else {
                    Ok(KeyValue::new(*key, (*value).to_owned()))
                }
            })
            .collect::<MetricResult<_>>()?;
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
            Instrument::Gauge(gauge) => BoundInstrument::Gauge(gauge.bind(&attributes)),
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
        series.insert(
            labels.iter().map(|label| (*label).to_owned()).collect(),
            value.clone(),
        );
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
    /// Binds this counter to the series `labels` names, resolving (or creating) it once. The
    /// returned handle records with no series lookup and no lock; hold one per fixed label set
    /// and clone it across threads. On a disabled (noop) instance nothing is validated or
    /// allocated, as with `add`.
    ///
    /// # Errors
    ///
    /// [`MetricError::InvalidLabels`] or [`MetricError::SeriesLimit`] from the series
    /// resolution (with an integer label schema, a label that is no integer too), and
    /// [`MetricError::Closed`] after shutdown.
    pub fn bind(&self, labels: &[&str]) -> MetricResult<BoundUpDownCounter> {
        Ok(BoundUpDownCounter {
            resolved: Resolved::bind(&self.handle, labels)?,
        })
    }
    /// Records one delta without returning validation failures; rejected observations are counted
    /// as provider failures instead.
    pub fn add(&self, labels: &[&str], value: i64) {
        self.handle.diagnose(self.try_add(labels, value));
    }
    /// # Errors
    /// Rejects invalid labels, exhausted budgets and closed providers.
    pub fn try_add(&self, labels: &[&str], value: i64) -> MetricResult<()> {
        self.bind(labels)?.try_add(value)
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
            /// Binds this snapshot to the series `labels` names, resolving (or creating) it once.
            /// The returned handle records with no series lookup and no lock; hold one per fixed
            /// label set and clone it across threads. On a disabled (noop) instance nothing is
            /// validated or allocated, as with `set`.
            ///
            /// # Errors
            ///
            /// [`MetricError::InvalidLabels`] or [`MetricError::SeriesLimit`] from the series
            /// resolution (with an integer label schema, a label that is no integer too), and
            /// [`MetricError::Closed`] after shutdown.
            pub fn bind(&self, labels: &[&str]) -> MetricResult<$bound> {
                Ok($bound {
                    resolved: Resolved::bind(&self.handle, labels)?,
                })
            }
            /// Publishes one snapshot without returning validation failures; rejected
            /// observations are counted as provider failures instead.
            pub fn set(&self, labels: &[&str], value: f64) {
                self.handle.diagnose(self.try_set(labels, value));
            }
            /// # Errors
            /// Rejects invalid values/labels, decreasing cumulative snapshots and closed providers.
            pub fn try_set(&self, labels: &[&str], value: f64) -> MetricResult<()> {
                if !self.handle.active()? {
                    return Ok(());
                }
                let cumulative = $kind == SnapshotKind::Cumulative;
                if !value.is_finite() || (cumulative && value < 0.0) {
                    return Err(MetricError::InvalidValue);
                }
                self.bind(labels)?.try_set(value)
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
    /// Binds this counter to the series `labels` names, resolving (or creating) it once. The
    /// returned handle records with no series lookup and no lock; hold one per fixed label set
    /// and clone it across threads. On a disabled (noop) instance nothing is validated or
    /// allocated, as with `inc`.
    ///
    /// # Errors
    ///
    /// [`MetricError::InvalidLabels`] or [`MetricError::SeriesLimit`] from the series
    /// resolution (with an integer label schema, a label that is no integer too), and
    /// [`MetricError::Closed`] after shutdown.
    pub fn bind(&self, labels: &[&str]) -> MetricResult<BoundCounter> {
        Ok(BoundCounter {
            resolved: Resolved::bind(&self.handle, labels)?,
        })
    }
    /// Records one addition without returning validation failures; rejected observations are
    /// counted as provider failures instead.
    pub fn inc(&self, labels: &[&str], value: u64) {
        self.handle.diagnose(self.try_inc(labels, value));
    }
    /// # Errors
    /// Returns an error for closed providers, invalid labels or series limits.
    pub fn try_inc(&self, labels: &[&str], value: u64) -> MetricResult<()> {
        self.bind(labels)?.try_inc(value)
    }
}

impl ProductGauge {
    /// Binds this gauge to the series `labels` names, resolving (or creating) it once. The
    /// returned handle records with no series lookup and no lock; hold one per fixed label set
    /// and clone it across threads. On a disabled (noop) instance nothing is validated or
    /// allocated, as with `set`.
    ///
    /// # Errors
    ///
    /// [`MetricError::InvalidLabels`] or [`MetricError::SeriesLimit`] from the series
    /// resolution (with an integer label schema, a label that is no integer too), and
    /// [`MetricError::Closed`] after shutdown.
    pub fn bind(&self, labels: &[&str]) -> MetricResult<BoundGauge> {
        Ok(BoundGauge {
            resolved: Resolved::bind(&self.handle, labels)?,
        })
    }
    /// Sets one absolute value without returning validation failures; rejected observations are
    /// counted as provider failures instead.
    pub fn set(&self, labels: &[&str], value: f64) {
        self.handle.diagnose(self.try_set(labels, value));
    }
    /// Records one delta without returning validation failures; rejected observations are
    /// counted as provider failures instead.
    pub fn add(&self, labels: &[&str], value: f64) {
        self.handle.diagnose(self.try_add(labels, value));
    }
    /// # Errors
    /// Returns an error for closed providers, invalid labels, series limits or non-finite values.
    pub fn try_set(&self, labels: &[&str], value: f64) -> MetricResult<()> {
        self.update(labels, value, GaugeUpdate::Set)
    }
    /// # Errors
    /// Returns an error for closed providers, invalid labels, series limits or non-finite results.
    pub fn try_add(&self, labels: &[&str], value: f64) -> MetricResult<()> {
        self.update(labels, value, GaugeUpdate::Add)
    }
    fn update(&self, labels: &[&str], value: f64, update: GaugeUpdate) -> MetricResult<()> {
        if !self.handle.active()? {
            return Ok(());
        }
        if !value.is_finite() {
            return Err(MetricError::InvalidValue);
        }
        self.bind(labels)?.update(value, update)
    }
}

impl ProductHistogram {
    /// Binds this histogram to the series `labels` names, resolving (or creating) it once. The
    /// returned handle records with no series lookup and no lock; hold one per fixed label set
    /// and clone it across threads. On a disabled (noop) instance nothing is validated or
    /// allocated, as with `observe`.
    ///
    /// # Errors
    ///
    /// [`MetricError::InvalidLabels`] or [`MetricError::SeriesLimit`] from the series
    /// resolution (with an integer label schema, a label that is no integer too), and
    /// [`MetricError::Closed`] after shutdown.
    pub fn bind(&self, labels: &[&str]) -> MetricResult<BoundHistogram> {
        Ok(BoundHistogram {
            resolved: Resolved::bind(&self.handle, labels)?,
        })
    }
    /// Records one observation without returning validation failures; rejected observations are
    /// counted as provider failures instead.
    pub fn observe(&self, labels: &[&str], value: f64) {
        self.handle.diagnose(self.try_observe(labels, value));
    }
    /// # Errors
    /// Returns an error for closed providers, invalid labels, series limits or invalid observations.
    pub fn try_observe(&self, labels: &[&str], value: f64) -> MetricResult<()> {
        if !self.handle.active()? {
            return Ok(());
        }
        if !value.is_finite() || value < 0.0 {
            return Err(MetricError::InvalidValue);
        }
        self.bind(labels)?.try_observe(value)
    }
}

/// A series resolved once by one of the typed `bind` methods: recording through it takes no
/// series-table lock and validates no labels. `series` is `None` on a disabled (noop) instance,
/// where `bind` validated and allocated nothing, as the unbound path does not either.
#[derive(Clone)]
struct Resolved {
    handle: MetricHandle,
    series: Option<Arc<Series>>,
}

impl Resolved {
    fn bind(handle: &MetricHandle, labels: &[&str]) -> MetricResult<Self> {
        let handle = handle.clone();
        if !handle.active()? {
            return Ok(Self {
                handle,
                series: None,
            });
        }
        let series = handle.series(labels)?;
        Ok(Self {
            handle,
            series: Some(series),
        })
    }

    /// The bound series; `None` on a disabled instance; `Closed` after shutdown.
    fn active(&self) -> MetricResult<Option<&Arc<Series>>> {
        if !self.handle.active()? {
            return Ok(None);
        }
        Ok(self.series.as_ref())
    }

    fn diagnose(&self, result: MetricResult<()>) {
        self.handle.diagnose(result);
    }
}

/// A counter bound to one resolved series ([`ProductCounter::bind`]): recording is lock-free and
/// validates no labels. Bind once per fixed label set and clone the handle across threads.
#[derive(Clone)]
pub struct BoundCounter {
    resolved: Resolved,
}

impl BoundCounter {
    /// Records one addition without returning validation failures; rejected observations are
    /// counted as provider failures instead.
    pub fn inc(&self, value: u64) {
        self.resolved.diagnose(self.try_inc(value));
    }
    /// # Errors
    /// Returns `Closed` after the provider shut down.
    pub fn try_inc(&self, value: u64) -> MetricResult<()> {
        let Some(series) = self.resolved.active()? else {
            return Ok(());
        };
        if let BoundInstrument::Counter(counter) = &series.instrument {
            counter.add(value);
            Ok(())
        } else {
            Err(MetricError::WrongKind)
        }
    }
}

/// A gauge bound to one resolved series ([`ProductGauge::bind`]): recording is lock-free and
/// validates no labels. Bind once per fixed label set and clone the handle across threads.
#[derive(Clone)]
pub struct BoundGauge {
    resolved: Resolved,
}

impl BoundGauge {
    /// Sets one absolute value without returning validation failures; rejected observations are
    /// counted as provider failures instead.
    pub fn set(&self, value: f64) {
        self.resolved.diagnose(self.try_set(value));
    }
    /// Records one delta without returning validation failures; rejected observations are
    /// counted as provider failures instead.
    pub fn add(&self, value: f64) {
        self.resolved.diagnose(self.try_add(value));
    }
    /// # Errors
    /// Returns an error for closed providers or non-finite values.
    pub fn try_set(&self, value: f64) -> MetricResult<()> {
        self.update(value, GaugeUpdate::Set)
    }
    /// # Errors
    /// Returns an error for closed providers or non-finite values or results.
    pub fn try_add(&self, value: f64) -> MetricResult<()> {
        self.update(value, GaugeUpdate::Add)
    }
    fn update(&self, value: f64, update: GaugeUpdate) -> MetricResult<()> {
        let Some(series) = self.resolved.active()? else {
            return Ok(());
        };
        if !value.is_finite() {
            return Err(MetricError::InvalidValue);
        }
        series.update_gauge(update, value)
    }
}

/// A histogram bound to one resolved series ([`ProductHistogram::bind`]): recording is lock-free
/// and validates no labels. Bind once per fixed label set and clone the handle across threads.
#[derive(Clone)]
pub struct BoundHistogram {
    resolved: Resolved,
}

impl BoundHistogram {
    /// Records one observation without returning validation failures; rejected observations are
    /// counted as provider failures instead.
    pub fn observe(&self, value: f64) {
        self.resolved.diagnose(self.try_observe(value));
    }
    /// # Errors
    /// Returns an error for closed providers or invalid observations.
    pub fn try_observe(&self, value: f64) -> MetricResult<()> {
        let Some(series) = self.resolved.active()? else {
            return Ok(());
        };
        if !value.is_finite() || value < 0.0 {
            return Err(MetricError::InvalidValue);
        }
        if let BoundInstrument::Histogram(histogram) = &series.instrument {
            histogram.record(value);
            Ok(())
        } else {
            Err(MetricError::WrongKind)
        }
    }
}

/// An up-down counter bound to one resolved series ([`ProductUpDownCounter::bind`]): recording is
/// lock-free and validates no labels. Bind once per fixed label set and clone the handle across
/// threads.
#[derive(Clone)]
pub struct BoundUpDownCounter {
    resolved: Resolved,
}

impl BoundUpDownCounter {
    /// Records one delta without returning validation failures; rejected observations are counted
    /// as provider failures instead.
    pub fn add(&self, value: i64) {
        self.resolved.diagnose(self.try_add(value));
    }
    /// # Errors
    /// Returns `Closed` after the provider shut down.
    pub fn try_add(&self, value: i64) -> MetricResult<()> {
        let Some(series) = self.resolved.active()? else {
            return Ok(());
        };
        if let BoundInstrument::UpDownCounter(counter) = &series.instrument {
            counter.add(value);
            Ok(())
        } else {
            Err(MetricError::WrongKind)
        }
    }
}

/// A cumulative snapshot bound to one resolved series ([`ProductSnapshotCounter::bind`]):
/// recording takes no lock and validates no labels.
#[derive(Clone)]
pub struct BoundSnapshotCounter {
    resolved: Resolved,
}

impl BoundSnapshotCounter {
    /// Publishes one snapshot without returning validation failures; rejected observations are
    /// counted as provider failures instead.
    pub fn set(&self, value: f64) {
        self.resolved.diagnose(self.try_set(value));
    }
    /// # Errors
    /// Rejects closed providers, non-finite or negative values, and decreases.
    pub fn try_set(&self, value: f64) -> MetricResult<()> {
        set_snapshot(&self.resolved, value, SnapshotKind::Cumulative)
    }
}

/// A level snapshot bound to one resolved series ([`ProductSnapshotUpDownCounter::bind`]):
/// recording takes no lock and validates no labels.
#[derive(Clone)]
pub struct BoundSnapshotUpDownCounter {
    resolved: Resolved,
}

impl BoundSnapshotUpDownCounter {
    /// Publishes one snapshot without returning validation failures; rejected observations are
    /// counted as provider failures instead.
    pub fn set(&self, value: f64) {
        self.resolved.diagnose(self.try_set(value));
    }
    /// # Errors
    /// Rejects closed providers and non-finite values.
    pub fn try_set(&self, value: f64) -> MetricResult<()> {
        set_snapshot(&self.resolved, value, SnapshotKind::Level)
    }
}

fn set_snapshot(resolved: &Resolved, value: f64, kind: SnapshotKind) -> MetricResult<()> {
    let Some(series) = resolved.active()? else {
        return Ok(());
    };
    if !value.is_finite() || (kind == SnapshotKind::Cumulative && value < 0.0) {
        return Err(MetricError::InvalidValue);
    }
    series.set_snapshot(value, kind)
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
