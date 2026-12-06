//! The jemalloc stats epoch refresh and its edge-triggered failure report.

use std::sync::atomic::{AtomicBool, Ordering};

/// Whether the last epoch refresh failed. Process-wide like the jemalloc epoch it tracks.
static FAILING: AtomicBool = AtomicBool::new(false);

/// Advances the jemalloc epoch so the following stats reads are current.
pub(crate) fn refresh() {
    report(&FAILING, tikv_jemalloc_ctl::epoch::advance());
}

/// Logs an epoch refresh result, edge-triggered: `stats()` runs on every metrics scrape, so a
/// persistent failure warns once, repeats are DEBUG and the first success after it is INFO.
fn report<T, E: std::error::Error + 'static>(failing: &AtomicBool, result: Result<T, E>) {
    match result {
        Ok(_) => {
            if failing.swap(false, Ordering::Relaxed) {
                aster_forge_logging::info!("jemalloc stats epoch refresh recovered");
            }
        }
        Err(error) => {
            if failing.swap(true, Ordering::Relaxed) {
                aster_forge_logging::debug!(
                    error = &error as &dyn std::error::Error,
                    "failed to refresh jemalloc stats epoch; stats may be stale"
                );
            } else {
                aster_forge_logging::warn!(
                    error = &error as &dyn std::error::Error,
                    "failed to refresh jemalloc stats epoch; stats may be stale"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests;
