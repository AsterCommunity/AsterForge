//! Pre-bound series handles (`ProductCounter::bind` and the other `bind`s): recording without the
//! series-table lock, the same exported values as the unbound path, the same validation errors,
//! nothing validated or allocated on a disabled (noop) instance, and concurrent bound updates
//! losing nothing.
use aster_forge_metrics::*;
#[cfg(feature = "backend-prometheus")]
use std::sync::Arc;
use std::time::Duration;

product_metrics! {
    struct BoundMetrics {
        counter: counter("bound", "events", "Events.", &["kind"]).with_unit("{event}"),
        gauge: gauge("bound", "active", "Active operations.", &["kind"]).with_unit("{stream}"),
        histogram: histogram_with_buckets("bound", "duration", "Duration.", &["kind"], &[0.1, 1.0]).with_unit("s"),
        up_down: up_down_counter("bound", "queue", "Queue depth.", &["kind"]).with_unit("{item}"),
        snapshot: observable_counter("bound", "snapshot", "Cumulative snapshot.", &["kind"]).with_unit("{item}"),
        level: observable_up_down_counter("bound", "level", "Level snapshot.", &["kind"]).with_unit("{item}"),
    }
}

#[cfg(feature = "backend-prometheus")]
fn prometheus_provider() -> MetricsProvider {
    MetricsProvider::builder()
        .with_prometheus()
        .unwrap()
        .build()
        .unwrap()
}

#[cfg(feature = "backend-prometheus")]
async fn scrape(provider: &MetricsProvider) -> String {
    provider
        .export_prometheus(Duration::from_secs(1))
        .await
        .expect("scrape")
}

/// The same observations recorded through the unbound methods and through bound handles export
/// byte-identical exposition, for every instrument kind.
#[cfg(feature = "backend-prometheus")]
#[tokio::test]
async fn bound_and_unbound_recording_export_the_same_values() {
    let unbound_provider = prometheus_provider();
    let bound_provider = prometheus_provider();
    let unbound = BoundMetrics::register(&unbound_provider).unwrap();
    let bound = BoundMetrics::register(&bound_provider).unwrap();

    unbound.counter.inc(&["a"], 3);
    unbound.counter.inc(&["a"], 4);
    unbound.gauge.set(&["a"], 5.0);
    unbound.gauge.add(&["a"], 1.5);
    unbound.gauge.add(&["b"], 2.0);
    unbound.histogram.observe(&["a"], 0.05);
    unbound.histogram.observe(&["a"], 0.5);
    unbound.up_down.add(&["a"], 3);
    unbound.up_down.add(&["a"], -5);
    unbound.snapshot.set(&["a"], 10.0);
    unbound.snapshot.set(&["a"], 12.0);
    unbound.level.set(&["a"], 4.0);
    unbound.level.set(&["a"], 2.0);

    let counter = bound.counter.bind(&["a"]).unwrap();
    counter.inc(3);
    counter.inc(4);
    let gauge_a = bound.gauge.bind(&["a"]).unwrap();
    gauge_a.set(5.0);
    gauge_a.add(1.5);
    bound.gauge.bind(&["b"]).unwrap().add(2.0);
    let histogram = bound.histogram.bind(&["a"]).unwrap();
    histogram.observe(0.05);
    histogram.observe(0.5);
    let up_down = bound.up_down.bind(&["a"]).unwrap();
    up_down.add(3);
    up_down.add(-5);
    let snapshot = bound.snapshot.bind(&["a"]).unwrap();
    snapshot.set(10.0);
    snapshot.set(12.0);
    let level = bound.level.bind(&["a"]).unwrap();
    level.set(4.0);
    level.set(2.0);

    let bound_text = scrape(&bound_provider).await;
    assert_eq!(bound_text, scrape(&unbound_provider).await);
    assert!(bound_text.contains("bound_events_total{kind=\"a\"} 7"));
    assert!(bound_text.contains("bound_active{kind=\"a\"} 6.5"));
    assert!(bound_text.contains("bound_active{kind=\"b\"} 2"));
    assert!(bound_text.contains("bound_queue{kind=\"a\"} -2"));
    assert!(bound_text.contains("bound_snapshot_total{kind=\"a\"} 12"));
    assert!(bound_text.contains("bound_level{kind=\"a\"} 2"));
    unbound_provider
        .shutdown(Duration::from_secs(1))
        .await
        .unwrap();
    bound_provider
        .shutdown(Duration::from_secs(1))
        .await
        .unwrap();
}

/// `bind` rejects the same labels as an observation: wrong count, an over-long value, a label
/// that is no integer on an integer schema, and one series past the per-instrument budget.
#[cfg(feature = "backend-prometheus")]
#[tokio::test]
async fn bind_validation_matches_observation() {
    let provider = MetricsProvider::builder()
        .with_limits(MetricsLimits {
            max_series_per_instrument: 1,
            max_label_bytes: 6,
            ..MetricsLimits::default()
        })
        .with_prometheus()
        .unwrap()
        .build()
        .unwrap();
    let metrics = BoundMetrics::register(&provider).unwrap();
    assert!(matches!(
        metrics.counter.bind(&[]),
        Err(MetricError::InvalidLabels)
    ));
    assert!(matches!(
        metrics.counter.bind(&["a", "b"]),
        Err(MetricError::InvalidLabels)
    ));
    assert!(matches!(
        metrics.counter.bind(&["too-long"]),
        Err(MetricError::InvalidLabels)
    ));
    let bound = metrics.counter.bind(&["direct"]).unwrap();
    assert!(
        matches!(
            metrics.counter.bind(&["second"]),
            Err(MetricError::SeriesLimit)
        ),
        "the series budget is spent once, at bind"
    );
    bound.inc(1);
    assert!(matches!(bound.try_inc(1), Ok(())));

    let provider = prometheus_provider();
    let handle = provider
        .register_batch(&[
            MetricDescriptor::gauge("typed", "status", "Status.", &["status"])
                .with_unit("{state}")
                .with_integer_labels(&["status"]),
        ])
        .unwrap()
        .remove(0);
    let gauge = ProductGauge::from_handle(handle).unwrap();
    assert!(matches!(
        gauge.bind(&["not-a-number"]),
        Err(MetricError::InvalidLabels)
    ));
    let bound = gauge.bind(&["200"]).unwrap();
    assert!(matches!(
        bound.try_set(f64::INFINITY),
        Err(MetricError::InvalidValue)
    ));
    assert!(matches!(bound.try_set(1.0), Ok(())));
    provider.shutdown(Duration::from_secs(1)).await.unwrap();
}

/// A disabled (noop) instance validates and allocates nothing at `bind`, as `try_*` records
/// nothing there; after shutdown both `bind` and bound recording are `Closed`, and `inc` counts
/// the rejected observation as a provider failure.
#[tokio::test]
async fn noop_bind_validates_nothing_allocates_nothing_and_closes() {
    let provider = MetricsProvider::builder().build().unwrap();
    let metrics = BoundMetrics::register(&provider).unwrap();
    let counter = metrics.counter.bind(&["too", "many"]).unwrap();
    counter.inc(1);
    let gauge = metrics.gauge.bind(&[]).unwrap();
    gauge.set(f64::NAN);
    assert_eq!(provider.observation_failures(), 0);

    provider.shutdown(Duration::from_secs(1)).await.unwrap();
    assert!(matches!(counter.try_inc(1), Err(MetricError::Closed)));
    assert!(matches!(gauge.try_set(1.0), Err(MetricError::Closed)));
    assert!(matches!(
        metrics.counter.bind(&["a"]),
        Err(MetricError::Closed)
    ));
    counter.inc(1);
    assert_eq!(provider.observation_failures(), 1);
}

/// A cumulative snapshot bound handle refuses to decrease exactly like the unbound one; a level
/// snapshot may.
#[cfg(feature = "backend-prometheus")]
#[tokio::test]
async fn bound_snapshots_keep_their_cumulative_rule() {
    let provider = prometheus_provider();
    let metrics = BoundMetrics::register(&provider).unwrap();
    let snapshot = metrics.snapshot.bind(&["a"]).unwrap();
    snapshot.try_set(5.0).unwrap();
    assert!(matches!(
        snapshot.try_set(4.0),
        Err(MetricError::InvalidValue)
    ));
    snapshot.try_set(6.0).unwrap();
    let level = metrics.level.bind(&["a"]).unwrap();
    level.try_set(5.0).unwrap();
    level.try_set(2.0).unwrap();
    let output = scrape(&provider).await;
    assert!(
        output.contains("bound_snapshot_total{kind=\"a\"} 6"),
        "{output}"
    );
    assert!(output.contains("bound_level{kind=\"a\"} 2"), "{output}");
    provider.shutdown(Duration::from_secs(1)).await.unwrap();
}

/// Concurrent bound updates lose nothing: 8 threads adding 1 to one counter and 1.0 to one gauge
/// (through bound handles shared across them) export 8000 each.
#[cfg(feature = "backend-prometheus")]
#[tokio::test]
async fn concurrent_bound_updates_do_not_lose_observations() {
    let provider = prometheus_provider();
    let metrics = Arc::new(BoundMetrics::register(&provider).unwrap());
    let counter = Arc::new(metrics.counter.bind(&["direct"]).unwrap());
    let gauge = Arc::new(metrics.gauge.bind(&["direct"]).unwrap());
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let counter = Arc::clone(&counter);
        let gauge = Arc::clone(&gauge);
        tasks.push(std::thread::spawn(move || {
            for _ in 0..1000 {
                counter.inc(1);
                gauge.add(1.0);
            }
        }));
    }
    for task in tasks {
        task.join().unwrap();
    }
    let output = scrape(&provider).await;
    assert!(
        output.contains("bound_events_total{kind=\"direct\"} 8000"),
        "{output}"
    );
    assert!(
        output.contains("bound_active{kind=\"direct\"} 8000"),
        "{output}"
    );
    provider.shutdown(Duration::from_secs(1)).await.unwrap();
}
