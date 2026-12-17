//! How many of the product's pending migrations one migration run applies: all of them (the
//! production path, [`super::run_product_migrations`]), or those up to a named migration (the
//! test-support stepper, `testing::run_product_migrations_until`). Both run inside the same
//! lock callback, so the stepper takes the production path and only stops the product step early.

#[cfg(any(test, feature = "test-support"))]
use std::sync::Arc;
#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::{AtomicBool, Ordering};

/// Where a partial run of the product's migrations stops (feature `test-support`).
#[cfg(any(test, feature = "test-support"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProductMigrationStop {
    /// Apply the pending product migrations before the named one, leaving it pending.
    Before(&'static str),
    /// Apply the pending product migrations up to and including the named one.
    Through(&'static str),
}

#[cfg(any(test, feature = "test-support"))]
impl ProductMigrationStop {
    /// The product migration the stop names.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Before(name) | Self::Through(name) => name,
        }
    }
}

/// The product step of one run.
pub(crate) enum ProductSteps {
    /// Every pending migration.
    All,
    /// The pending migrations up to `stop`. `not_pending` is set when `stop` names no pending
    /// migration (it already ran), in which case none runs.
    #[cfg(any(test, feature = "test-support"))]
    Until {
        stop: ProductMigrationStop,
        not_pending: Arc<AtomicBool>,
    },
}

impl ProductSteps {
    /// The step count for sea-orm's `up` (`None`: all) and the migrations it applies, in run
    /// order, from the pending migrations the history classification read under the lock (the
    /// same ones sea-orm finds pending: the classification refused a history with a gap or an
    /// unknown version).
    pub(crate) fn select<'p>(&self, pending: &'p [String]) -> (Option<u32>, &'p [String]) {
        match self {
            Self::All => (None, pending),
            #[cfg(any(test, feature = "test-support"))]
            Self::Until { stop, not_pending } => until(*stop, not_pending, pending),
        }
    }
}

/// The pending migrations before or through `stop`; none, with `not_pending` set, when `stop`
/// names no pending migration.
#[cfg(any(test, feature = "test-support"))]
fn until<'p>(
    stop: ProductMigrationStop,
    not_pending: &AtomicBool,
    pending: &'p [String],
) -> (Option<u32>, &'p [String]) {
    let Some(position) = pending.iter().position(|name| name == stop.name()) else {
        not_pending.store(true, Ordering::Relaxed);
        return (Some(0), &[]);
    };
    let count = match stop {
        ProductMigrationStop::Before(_) => position,
        ProductMigrationStop::Through(_) => position.saturating_add(1),
    };
    // A product has far fewer than `u32::MAX` migrations.
    (
        Some(u32::try_from(count).unwrap_or(u32::MAX)),
        pending.get(..count).unwrap_or(pending),
    )
}
