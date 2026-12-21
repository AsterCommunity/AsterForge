//! Rate-limit metrics hook.
//!
//! Every tier reports each decision ([`RateLimitEvent`]) to the [`RateLimitMetrics`] its
//! [`RateLimitTier`](super::RateLimitTier) holds, so counting never depends on a product
//! remembering to do it. The recorder decides labels and instruments;
//! [`RateLimitClientMetrics`] (feature `metrics`) is the one Forge ships.

use std::sync::Arc;

use aster_forge_utils::reverse_dns::ReverseDns;

/// What a tier decided for one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitOutcome {
    /// The request passed.
    Admitted,
    /// The key's quota is spent; the request got a 429.
    Limited,
    /// The shared store gave no quota decision and the request got a 429: the store was
    /// unavailable under [`GcraFallback::Refuse`](aster_forge_cache::GcraFallback::Refuse), it
    /// answered with an error, or the local fallback's bucket map was full.
    Refused,
}

impl RateLimitOutcome {
    /// The outcome as a static `snake_case` string, for metric labels and the `outcome` log
    /// field.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Admitted => "admitted",
            Self::Limited => "limited",
            Self::Refused => "refused",
        }
    }
}

/// Where a tier's decision came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitSource {
    /// The in-process `governor` limiter: the cache is per process.
    Process,
    /// The cache's shared GCRA bucket (Redis): one limit across every instance.
    Shared,
    /// This instance's local bucket, because the shared store was unavailable under
    /// [`GcraFallback::Local`](aster_forge_cache::GcraFallback::Local).
    LocalFallback,
}

impl RateLimitSource {
    /// The source as a static `snake_case` string, for metric labels and the `source` log field.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Process => "process",
            Self::Shared => "shared",
            Self::LocalFallback => "local_fallback",
        }
    }
}

/// One decision of one tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimitEvent<'a> {
    tier: &'a ReverseDns,
    outcome: RateLimitOutcome,
    source: RateLimitSource,
}

impl<'a> RateLimitEvent<'a> {
    pub(crate) const fn new(
        tier: &'a ReverseDns,
        outcome: RateLimitOutcome,
        source: RateLimitSource,
    ) -> Self {
        Self {
            tier,
            outcome,
            source,
        }
    }

    /// The tier's id: a fixed set chosen at startup, so it is a low-cardinality label.
    #[must_use]
    pub const fn tier(&self) -> &'a ReverseDns {
        self.tier
    }

    /// What the tier decided.
    #[must_use]
    pub const fn outcome(&self) -> RateLimitOutcome {
        self.outcome
    }

    /// Where the decision came from. A decision with [`RateLimitSource::LocalFallback`] is a
    /// fallback use.
    #[must_use]
    pub const fn source(&self) -> RateLimitSource {
        self.source
    }
}

/// Receives the decisions of rate-limit tiers.
pub trait RateLimitMetricsRecorder: Send + Sync {
    /// Records one decision. Called on the request path for every request a tier checks; keep it
    /// cheap.
    fn record(&self, event: RateLimitEvent<'_>);
}

/// The metrics a tier reports to: a recorder, or explicitly none.
#[derive(Clone)]
pub struct RateLimitMetrics {
    recorder: Option<Arc<dyn RateLimitMetricsRecorder>>,
}

impl RateLimitMetrics {
    /// Reports to `recorder`.
    #[must_use]
    pub fn new(recorder: Arc<dyn RateLimitMetricsRecorder>) -> Self {
        Self {
            recorder: Some(recorder),
        }
    }

    /// Reports nothing: an explicit choice (tests, tools), visible at the call site.
    #[must_use]
    pub const fn disabled() -> Self {
        Self { recorder: None }
    }

    pub(crate) fn record(&self, event: RateLimitEvent<'_>) {
        if let Some(recorder) = &self.recorder {
            recorder.record(event);
        }
    }
}

impl std::fmt::Debug for RateLimitMetrics {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RateLimitMetrics")
            .field("enabled", &self.recorder.is_some())
            .finish()
    }
}

#[cfg(feature = "metrics")]
aster_forge_metrics::product_metrics! {
    struct RateLimitMetricSet {
        decisions: counter("", "aster.http.rate_limit.decisions", "aster.http.rate_limit.decisions under astercosm-metrics/v1.", &["tier", "outcome", "source"]).with_unit("{decision}"),
    }
}

/// Rate-limit metrics on an `aster_forge_metrics` provider (feature `metrics`): every decision
/// counted under `aster.http.rate_limit.decisions`, labelled `tier` (the tier's id), `outcome`
/// (`admitted`, `limited`, `refused`) and `source` (`process`, `shared`, `local_fallback`; the
/// last one counts fallback uses).
///
/// Build it once per provider and hand each tier
/// `RateLimitMetrics::new(Arc::new(metrics.clone()))`; clones share the same instruments.
/// Registering it twice on one provider is a duplicate-registration error.
#[cfg(feature = "metrics")]
#[derive(Clone)]
pub struct RateLimitClientMetrics {
    metrics: Arc<RateLimitMetricSet>,
    bound: Arc<RateLimitBoundSeries>,
}

/// The nine `(outcome, source)` pairs of a tier's decision counter, bound once per tier id the
/// first time that tier records, so later decisions take no series-table lock.
#[cfg(feature = "metrics")]
struct RateLimitBoundSeries {
    tiers: std::sync::RwLock<
        std::collections::HashMap<String, [aster_forge_metrics::BoundCounter; 9]>,
    >,
}

#[cfg(feature = "metrics")]
impl RateLimitBoundSeries {
    fn new() -> Self {
        Self {
            tiers: std::sync::RwLock::new(std::collections::HashMap::new()),
        }
    }

    fn bind(metrics: &RateLimitMetricSet, tier: &str) -> [aster_forge_metrics::BoundCounter; 9] {
        let bind = |outcome: &str, source: &str| metrics.decisions.bind(&[tier, outcome, source]);
        [
            bind("admitted", "process"),
            bind("admitted", "shared"),
            bind("admitted", "local_fallback"),
            bind("limited", "process"),
            bind("limited", "shared"),
            bind("limited", "local_fallback"),
            bind("refused", "process"),
            bind("refused", "shared"),
            bind("refused", "local_fallback"),
        ]
    }

    fn record(&self, metrics: &RateLimitMetricSet, event: RateLimitEvent<'_>) {
        let tier = event.tier().as_str();
        let slot = Self::slot(event);
        if let Ok(tiers) = self.tiers.read()
            && let Some(counter) = tiers.get(tier).and_then(|handles| handles.get(slot))
        {
            counter.inc(1);
            return;
        }
        let Ok(mut tiers) = self.tiers.write() else {
            return;
        };
        let handles = tiers
            .entry(tier.to_owned())
            .or_insert_with(|| Self::bind(metrics, tier));
        if let Some(counter) = handles.get(slot) {
            counter.inc(1);
        }
    }

    fn slot(event: RateLimitEvent<'_>) -> usize {
        match (event.outcome(), event.source()) {
            (RateLimitOutcome::Admitted, RateLimitSource::Process) => 0,
            (RateLimitOutcome::Admitted, RateLimitSource::Shared) => 1,
            (RateLimitOutcome::Admitted, RateLimitSource::LocalFallback) => 2,
            (RateLimitOutcome::Limited, RateLimitSource::Process) => 3,
            (RateLimitOutcome::Limited, RateLimitSource::Shared) => 4,
            (RateLimitOutcome::Limited, RateLimitSource::LocalFallback) => 5,
            (RateLimitOutcome::Refused, RateLimitSource::Process) => 6,
            (RateLimitOutcome::Refused, RateLimitSource::Shared) => 7,
            (RateLimitOutcome::Refused, RateLimitSource::LocalFallback) => 8,
        }
    }
}

#[cfg(feature = "metrics")]
impl RateLimitClientMetrics {
    /// Registers the `aster.http.rate_limit.*` instruments on `provider`.
    ///
    /// # Errors
    ///
    /// Returns a registration error, without registering anything, when the provider rejects
    /// the schema (for example because it is already registered).
    pub fn new(
        provider: &aster_forge_metrics::MetricsProvider,
    ) -> aster_forge_metrics::MetricResult<Self> {
        let metrics = Arc::new(RateLimitMetricSet::register(provider)?);
        Ok(Self {
            metrics,
            bound: Arc::new(RateLimitBoundSeries::new()),
        })
    }
}

#[cfg(feature = "metrics")]
impl std::fmt::Debug for RateLimitClientMetrics {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RateLimitClientMetrics")
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "metrics")]
impl RateLimitMetricsRecorder for RateLimitClientMetrics {
    fn record(&self, event: RateLimitEvent<'_>) {
        self.bound.record(&self.metrics, event);
    }
}
