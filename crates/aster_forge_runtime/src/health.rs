//! Product-neutral health report models and runner.
//!
//! The types in this module describe component health and aggregate status.
//! Product crates decide which components to probe and how to map the report
//! into HTTP responses, task results, metrics, or admin UI payloads.

mod registry;
mod report;

pub use registry::{
    HealthCheckDescriptor, HealthCheckOptions, HealthCheckRegistry, HealthCheckRegistryBuilder,
    HealthCheckRequirement, HealthCheckScope, HealthCheckScopes,
};
pub use report::{
    HealthComponentDetail, HealthComponentDetailValue, HealthComponentReport,
    HealthMetricsRecorder, HealthStatus, SystemHealthReport,
};

use std::time::Duration;

fn duration_seconds(duration: Duration) -> f64 {
    duration.as_secs_f64()
}

fn saturating_duration_millis(duration: Duration) -> u64 {
    aster_forge_utils::numbers::duration_to_u64_millis_saturating(duration)
}

fn duration_millis_display_value(duration_millis: u64) -> String {
    if duration_millis < 1_000 {
        format!("{duration_millis}ms")
    } else {
        let seconds = duration_millis / 1_000;
        let fractional_millis = duration_millis % 1_000;
        format!("{seconds}.{fractional_millis:03}s")
    }
}

#[cfg(test)]
mod tests;
