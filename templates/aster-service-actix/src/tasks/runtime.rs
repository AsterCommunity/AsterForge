//! Background task runtime component integration.
//!
//! Keep product task kind, payload, result, lane policy, and execution bodies in this module tree.
//! Forge owns the handle collection and shutdown mechanics.

/// Creates the background task component used by the product entrypoint.
pub fn background_tasks_component(
    metrics: aster_forge_metrics::SharedMetricsRecorder,
) -> aster_forge_tasks::BackgroundTaskComponent {
    aster_forge_tasks::BackgroundTaskComponent::new(aster_forge_tasks::BACKGROUND_TASKS_COMPONENT)
        .spawn(move |shutdown_token| {
            // Register process-owned loops here. Durable `TaskConsumer`s go in with
            // `.consumer(consumer, config)`: Forge runs them and stops their claiming at shutdown.
            // Only singleton scheduling belongs in `LeasedScheduledRuntimeConfig`.
            // See docs/src/content/docs/crates/aster_forge_tasks.md for the claim and
            // cancellation contracts.
            let mut tasks = aster_forge_tasks::BackgroundTasks::with_shutdown_token(shutdown_token);
            if let Some(task) = metrics.system_metrics_updater_task(tasks.shutdown_token()) {
                tasks.push(task);
            }
            tasks
        })
}
