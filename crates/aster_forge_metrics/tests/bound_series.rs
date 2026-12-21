//! Bound series handles (`ProductCounter::bind` and the other `bind`s): recording without the
//! series-table lock, the same exported values as binding on every call, errors surfaced on the
//! handle, nothing validated or allocated on a disabled (noop) instance, and concurrent bound
//! updates losing nothing.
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

/// The same observations recorded by binding on every call and through pre-bound handles export
/// byte-identical exposition, for every instrument kind.
#[cfg(feature = "backend-prometheus")]
#[tokio::test]
async fn per_call_bind_and_prebound_recording_export_the_same_values() {
    let per_call_provider = prometheus_provider();
    let bound_provider = prometheus_provider();
    let per_call = BoundMetrics::register(&per_call_provider).unwrap();
    let bound = BoundMetrics::register(&bound_provider).unwrap();

    per_call.counter.bind(&["a"]).inc(3);
    per_call.counter.bind(&["a"]).inc(4);
    per_call.gauge.bind(&["a"]).set(5.0);
    per_call.gauge.bind(&["a"]).add(1.5);
    per_call.gauge.bind(&["b"]).add(2.0);
    per_call.histogram.bind(&["a"]).observe(0.05);
    per_call.histogram.bind(&["a"]).observe(0.5);
    per_call.up_down.bind(&["a"]).add(3);
    per_call.up_down.bind(&["a"]).add(-5);
    per_call.snapshot.bind(&["a"]).set(10.0);
    per_call.snapshot.bind(&["a"]).set(12.0);
    per_call.level.bind(&["a"]).set(4.0);
    per_call.level.bind(&["a"]).set(2.0);

    let counter = bound.counter.bind(&["a"]);
    counter.inc(3);
    counter.inc(4);
    let gauge_a = bound.gauge.bind(&["a"]);
    gauge_a.set(5.0);
    gauge_a.add(1.5);
    bound.gauge.bind(&["b"]).add(2.0);
    let histogram = bound.histogram.bind(&["a"]);
    histogram.observe(0.05);
    histogram.observe(0.5);
    let up_down = bound.up_down.bind(&["a"]);
    up_down.add(3);
    up_down.add(-5);
    let snapshot = bound.snapshot.bind(&["a"]);
    snapshot.set(10.0);
    snapshot.set(12.0);
    let level = bound.level.bind(&["a"]);
    level.set(4.0);
    level.set(2.0);

    let bound_text = scrape(&bound_provider).await;
    assert_eq!(bound_text, scrape(&per_call_provider).await);
    assert!(bound_text.contains("bound_events_total{kind=\"a\"} 7"));
    assert!(bound_text.contains("bound_active{kind=\"a\"} 6.5"));
    assert!(bound_text.contains("bound_active{kind=\"b\"} 2"));
    assert!(bound_text.contains("bound_queue{kind=\"a\"} -2"));
    assert!(bound_text.contains("bound_snapshot_total{kind=\"a\"} 12"));
    assert!(bound_text.contains("bound_level{kind=\"a\"} 2"));
    per_call_provider
        .shutdown(Duration::from_secs(1))
        .await
        .unwrap();
    bound_provider
        .shutdown(Duration::from_secs(1))
        .await
        .unwrap();
}

/// `bind` itself never fails: validation errors are carried by the handle and surface through
/// `try_*`, while infallible records count them as provider failures. Wrong count, an over-long
/// value, a non-integer label on an integer schema and one series past the per-instrument budget
/// behave that way.
#[cfg(feature = "backend-prometheus")]
#[tokio::test]
async fn bind_errors_surface_on_the_handle() {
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
        metrics.counter.bind(&[]).try_inc(1),
        Err(MetricError::InvalidLabels)
    ));
    assert!(matches!(
        metrics.counter.bind(&["a", "b"]).try_inc(1),
        Err(MetricError::InvalidLabels)
    ));
    assert!(matches!(
        metrics.counter.bind(&["too-long"]).try_inc(1),
        Err(MetricError::InvalidLabels)
    ));
    let bound = metrics.counter.bind(&["direct"]);
    assert!(matches!(bound.try_inc(1), Ok(())));
    let over_limit = metrics.counter.bind(&["second"]);
    assert!(
        matches!(over_limit.try_inc(1), Err(MetricError::SeriesLimit)),
        "the series budget is spent once, at bind"
    );
    let failures_before = provider.observation_failures();
    over_limit.inc(1);
    assert_eq!(provider.observation_failures(), failures_before + 1);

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
        gauge.bind(&["not-a-number"]).try_set(1.0),
        Err(MetricError::InvalidLabels)
    ));
    let bound = gauge.bind(&["200"]);
    assert!(matches!(
        bound.try_set(f64::INFINITY),
        Err(MetricError::InvalidValue)
    ));
    assert!(matches!(bound.try_set(1.0), Ok(())));
    provider.shutdown(Duration::from_secs(1)).await.unwrap();
}

/// A disabled (noop) instance validates and allocates nothing: `bind` stores no error there and
/// infallible records count nothing as a provider failure; after shutdown both a handle bound
/// before it and one bound after it are `Closed`, and `inc` counts the rejected observation.
#[tokio::test]
async fn noop_bind_validates_nothing_allocates_nothing_and_closes() {
    let provider = MetricsProvider::builder().build().unwrap();
    let metrics = BoundMetrics::register(&provider).unwrap();
    let counter = metrics.counter.bind(&["too", "many"]);
    assert!(matches!(counter.try_inc(1), Ok(())));
    counter.inc(1);
    let gauge = metrics.gauge.bind(&[]);
    assert!(matches!(gauge.try_set(f64::NAN), Ok(())));
    gauge.set(f64::NAN);
    assert_eq!(provider.observation_failures(), 0);

    provider.shutdown(Duration::from_secs(1)).await.unwrap();
    assert!(matches!(counter.try_inc(1), Err(MetricError::Closed)));
    assert!(matches!(gauge.try_set(1.0), Err(MetricError::Closed)));
    assert!(matches!(
        metrics.counter.bind(&["a"]).try_inc(1),
        Err(MetricError::Closed)
    ));
    counter.inc(1);
    assert_eq!(provider.observation_failures(), 1);
}

/// A cumulative snapshot bound handle refuses to decrease like any snapshot record; a level
/// snapshot may.
#[cfg(feature = "backend-prometheus")]
#[tokio::test]
async fn bound_snapshots_keep_their_cumulative_rule() {
    let provider = prometheus_provider();
    let metrics = BoundMetrics::register(&provider).unwrap();
    let snapshot = metrics.snapshot.bind(&["a"]);
    snapshot.try_set(5.0).unwrap();
    assert!(matches!(
        snapshot.try_set(4.0),
        Err(MetricError::InvalidValue)
    ));
    snapshot.try_set(6.0).unwrap();
    let level = metrics.level.bind(&["a"]);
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
    let counter = Arc::new(metrics.counter.bind(&["direct"]));
    let gauge = Arc::new(metrics.gauge.bind(&["direct"]));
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

/// Concurrent bound gauge `set`s followed by one final `set` export that final value: a gauge is
/// observed at collection from its atomic, so concurrent writes never leave the exported value
/// behind the last committed one.
#[cfg(feature = "backend-prometheus")]
#[tokio::test]
async fn concurrent_gauge_sets_export_the_latest_committed_value() {
    let provider = prometheus_provider();
    let metrics = BoundMetrics::register(&provider).unwrap();
    let gauge = Arc::new(metrics.gauge.bind(&["race"]));
    let barrier = Arc::new(std::sync::Barrier::new(8));
    let mut tasks = Vec::new();
    for index in 0..8_u32 {
        let gauge = Arc::clone(&gauge);
        let barrier = Arc::clone(&barrier);
        tasks.push(std::thread::spawn(move || {
            barrier.wait();
            for step in 0..500_u32 {
                gauge.set(f64::from(index) * 1000.0 + f64::from(step));
            }
        }));
    }
    for task in tasks {
        task.join().unwrap();
    }
    gauge.set(123_456.5);
    let output = scrape(&provider).await;
    assert!(
        output.contains("bound_active{kind=\"race\"} 123456.5"),
        "{output}"
    );
    provider.shutdown(Duration::from_secs(1)).await.unwrap();
}
