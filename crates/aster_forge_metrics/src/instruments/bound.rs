//! The pre-bound series handles (`Product*::bind`): a series resolved once, recorded without
//! the series table's lock.

use std::sync::Arc;

use super::{
    BoundInstrument, GaugeUpdate, MetricError, MetricHandle, MetricResult, Series, SnapshotKind,
};

/// A series resolved once by one of the typed `bind` methods: recording through it takes no
/// series-table lock and validates no labels. `bind` never fails; what resolving the series
/// answered is kept here: `Ok(None)` on a disabled (noop) instance, which validated and allocated
/// nothing, and `Err` for a refused bind (invalid labels, series limit, closed provider), which
/// the handle's `try_*` methods return and its `inc`/`set`/`add`/`observe` methods count as an
/// observation failure, as before.
#[derive(Clone)]
pub(super) struct Resolved {
    handle: MetricHandle,
    series: Result<Option<Arc<Series>>, MetricError>,
}

impl Resolved {
    pub(super) fn bind(handle: &MetricHandle, labels: &[&str]) -> Self {
        let handle = handle.clone();
        let series = handle
            .active()
            .and_then(|enabled| enabled.then(|| handle.series(labels)).transpose());
        Self { handle, series }
    }

    /// The bound series; `Closed` after shutdown (checked first, as the unbound path did);
    /// the bind's refusal; `None` on a disabled instance.
    fn active(&self) -> MetricResult<Option<&Arc<Series>>> {
        if !self.handle.active()? {
            return Ok(None);
        }
        match &self.series {
            Ok(series) => Ok(series.as_ref()),
            Err(error) => Err(error.clone()),
        }
    }

    fn diagnose(&self, result: MetricResult<()>) {
        self.handle.diagnose(result);
    }
}

/// A counter bound to one resolved series ([`crate::ProductCounter::bind`]): recording is lock-free and
/// validates no labels. Bind once per fixed label set and clone the handle across threads.
#[derive(Clone)]
pub struct BoundCounter {
    pub(super) resolved: Resolved,
}

impl BoundCounter {
    /// Records one addition without returning validation failures; rejected observations are
    /// counted as provider failures instead.
    pub fn inc(&self, value: u64) {
        self.resolved.diagnose(self.try_inc(value));
    }
    /// # Errors
    /// Returns the bind's refusal (`InvalidLabels`, `SeriesLimit`), `Closed` after the provider
    /// shut down, or `WrongKind`.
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

/// A gauge bound to one resolved series ([`crate::ProductGauge::bind`]): recording is lock-free and
/// validates no labels. Bind once per fixed label set and clone the handle across threads.
#[derive(Clone)]
pub struct BoundGauge {
    pub(super) resolved: Resolved,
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
    /// Returns the bind's refusal (`InvalidLabels`, `SeriesLimit`), `Closed` after the provider
    /// shut down, or `InvalidValue` for a non-finite value or result.
    pub fn try_set(&self, value: f64) -> MetricResult<()> {
        self.update(value, GaugeUpdate::Set)
    }
    /// # Errors
    /// Returns the bind's refusal (`InvalidLabels`, `SeriesLimit`), `Closed` after the provider
    /// shut down, or `InvalidValue` for a non-finite value or result.
    pub fn try_add(&self, value: f64) -> MetricResult<()> {
        self.update(value, GaugeUpdate::Add)
    }
    pub(super) fn update(&self, value: f64, update: GaugeUpdate) -> MetricResult<()> {
        let Some(series) = self.resolved.active()? else {
            return Ok(());
        };
        if !value.is_finite() {
            return Err(MetricError::InvalidValue);
        }
        series.update_gauge(update, value)
    }
}

/// A histogram bound to one resolved series ([`crate::ProductHistogram::bind`]): recording is lock-free
/// and validates no labels. Bind once per fixed label set and clone the handle across threads.
#[derive(Clone)]
pub struct BoundHistogram {
    pub(super) resolved: Resolved,
}

impl BoundHistogram {
    /// Records one observation without returning validation failures; rejected observations are
    /// counted as provider failures instead.
    pub fn observe(&self, value: f64) {
        self.resolved.diagnose(self.try_observe(value));
    }
    /// # Errors
    /// Returns the bind's refusal (`InvalidLabels`, `SeriesLimit`), `Closed` after the provider
    /// shut down, or `InvalidValue` for a negative or non-finite value.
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

/// An up-down counter bound to one resolved series ([`crate::ProductUpDownCounter::bind`]): recording is
/// lock-free and validates no labels. Bind once per fixed label set and clone the handle across
/// threads.
#[derive(Clone)]
pub struct BoundUpDownCounter {
    pub(super) resolved: Resolved,
}

impl BoundUpDownCounter {
    /// Records one delta without returning validation failures; rejected observations are counted
    /// as provider failures instead.
    pub fn add(&self, value: i64) {
        self.resolved.diagnose(self.try_add(value));
    }
    /// # Errors
    /// Returns the bind's refusal (`InvalidLabels`, `SeriesLimit`), `Closed` after the provider
    /// shut down, or `WrongKind`.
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

/// A cumulative snapshot bound to one resolved series ([`crate::ProductSnapshotCounter::bind`]):
/// recording takes no lock and validates no labels.
#[derive(Clone)]
pub struct BoundSnapshotCounter {
    pub(super) resolved: Resolved,
}

impl BoundSnapshotCounter {
    /// Publishes one snapshot without returning validation failures; rejected observations are
    /// counted as provider failures instead.
    pub fn set(&self, value: f64) {
        self.resolved.diagnose(self.try_set(value));
    }
    /// # Errors
    /// Returns the bind's refusal (`InvalidLabels`, `SeriesLimit`), `Closed` after the provider
    /// shut down, or `InvalidValue` for a non-finite, negative or decreasing value.
    pub fn try_set(&self, value: f64) -> MetricResult<()> {
        set_snapshot(&self.resolved, value, SnapshotKind::Cumulative)
    }
}

/// A level snapshot bound to one resolved series ([`crate::ProductSnapshotUpDownCounter::bind`]):
/// recording takes no lock and validates no labels.
#[derive(Clone)]
pub struct BoundSnapshotUpDownCounter {
    pub(super) resolved: Resolved,
}

impl BoundSnapshotUpDownCounter {
    /// Publishes one snapshot without returning validation failures; rejected observations are
    /// counted as provider failures instead.
    pub fn set(&self, value: f64) {
        self.resolved.diagnose(self.try_set(value));
    }
    /// # Errors
    /// Returns the bind's refusal (`InvalidLabels`, `SeriesLimit`), `Closed` after the provider
    /// shut down, or `InvalidValue` for a non-finite value.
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
