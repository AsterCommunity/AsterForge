//! The pre-bound series handles (`Product*::bind`): a series resolved once, recorded without
//! the series table's lock.

use std::sync::Arc;

use super::{
    BoundInstrument, GaugeUpdate, MetricError, MetricHandle, MetricResult, Series, SnapshotKind,
};

/// A series resolved once by one of the typed `bind` methods: recording through it takes no
/// series-table lock and validates no labels. `series` is `None` on a disabled (noop) instance,
/// where `bind` validated and allocated nothing, as the unbound path does not either.
#[derive(Clone)]
pub(super) struct Resolved {
    handle: MetricHandle,
    series: Option<Arc<Series>>,
}

impl Resolved {
    pub(super) fn bind(handle: &MetricHandle, labels: &[&str]) -> MetricResult<Self> {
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
    /// Returns an error for closed providers or non-finite values.
    pub fn try_set(&self, value: f64) -> MetricResult<()> {
        self.update(value, GaugeUpdate::Set)
    }
    /// # Errors
    /// Returns an error for closed providers or non-finite values or results.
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
    /// Rejects closed providers, non-finite or negative values, and decreases.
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
