//! The jemalloc stats epoch refresh and its edge-triggered failure report.

use aster_forge_logging::FailureEdge;

/// Whether epoch refreshes are failing. Process-wide like the jemalloc epoch it tracks.
static FAILING: FailureEdge = FailureEdge::new();

/// Advances the jemalloc epoch so the following stats reads are current.
pub(crate) fn refresh() {
    report(&FAILING, tikv_jemalloc_ctl::epoch::advance());
}

/// Logs an epoch refresh result, edge-triggered: `stats()` runs on every metrics scrape, so a
/// persistent failure warns once, repeats are DEBUG and the first success after it is INFO.
fn report<T, E: std::error::Error + 'static>(failing: &FailureEdge, result: Result<T, E>) {
    match result {
        Ok(_) => {
            if failing.recovered() == aster_forge_logging::Recovery::RunEnded {
                aster_forge_logging::info!("jemalloc stats epoch refresh recovered");
            }
        }
        Err(error) => {
            if failing.failed() == aster_forge_logging::FailureRun::Started {
                aster_forge_logging::warn!(
                    error = &error as &dyn std::error::Error,
                    "failed to refresh jemalloc stats epoch; stats may be stale"
                );
            } else {
                aster_forge_logging::debug!(
                    error = &error as &dyn std::error::Error,
                    "failed to refresh jemalloc stats epoch; stats may be stale"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests;
