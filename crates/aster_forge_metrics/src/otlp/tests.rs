#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]
use super::*;
use crate::{MetricDescriptor, MetricsProvider, ProductCounter};
use std::{
    io::{Read, Write},
    net::TcpListener,
};

pub(crate) fn receiver(
    status: &str,
    response: Vec<u8>,
) -> (String, std::thread::JoinHandle<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/v1/metrics", listener.local_addr().unwrap());
    let status = status.to_owned();
    let thread = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut data = Vec::new();
        let mut buffer = [0_u8; 4096];
        loop {
            let count = stream.read(&mut buffer).unwrap();
            assert!(count > 0);
            data.extend_from_slice(&buffer[..count]);
            if let Some(offset) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                let headers = std::str::from_utf8(&data[..offset])
                    .unwrap()
                    .to_ascii_lowercase();
                let length: usize = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .unwrap()
                    .parse()
                    .unwrap();
                if data.len() >= offset + 4 + length {
                    assert!(headers.contains("authorization: static-secret"));
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        response.len()
                    );
                    let _ = stream.write_all(&response);
                    return data[offset + 4..offset + 4 + length].to_vec();
                }
            }
        }
    });
    (endpoint, thread)
}

fn config(endpoint: String) -> OtlpMetricsConfig {
    OtlpMetricsConfig {
        endpoint,
        headers: BTreeMap::from([("authorization".into(), "static-secret".into())]),
        timeout: Duration::from_millis(250),
        interval: Duration::from_mins(1),
        max_request_bytes: 1024 * 1024,
        max_response_bytes: 1024,
        outbound_http: outbound_http(),
    }
}

/// Forge's default; the tests' product compiles one backend into `aster_forge_http`.
pub(crate) fn outbound_http() -> Option<aster_forge_http::HttpClientBuilder> {
    None
}

/// An `https` endpoint needs a TLS backend in `aster_forge_http`: validation passes with one
/// and fails at startup with the shared error without one; `http` needs none. Which branch
/// runs depends on the build (no backend in this crate's own sets, one in workspace builds).
#[test]
fn an_https_endpoint_requires_a_tls_backend() {
    let https = config("https://collector.invalid/v1/metrics".into());
    match aster_forge_http::require_tls("an https:// OTLP metrics endpoint") {
        Ok(()) => assert!(matches!(https.validate(), Ok(()))),
        Err(missing) => {
            let error = https.validate().expect_err("no TLS backend");
            assert!(matches!(error, MetricError::Tls(found) if found == missing));
            assert_eq!(
                error.to_string(),
                "the metrics configuration requires TLS, which this build lacks"
            );
            let source = std::error::Error::source(&error)
                .expect("the shared error")
                .to_string();
            assert!(source.contains("`rustls-aws-lc-rs`"), "{source}");
        }
    }
    assert!(matches!(
        config("http://collector.invalid/v1/metrics".into()).validate(),
        Ok(())
    ));
}
#[test]
fn default_outbound_http_uses_the_compiled_backend_without_a_proxy() {
    let mut config = config("http://127.0.0.1:9/v1/metrics".into());
    config.outbound_http = None;
    let http = HttpExporter::http_builder(&config).settings();
    HttpExporter::new(config, OtlpExportDiagnostics::default()).unwrap();
    assert_eq!(http.proxy, aster_forge_http::HttpProxySetting::Disabled);
    assert_eq!(http.timeout, Some(Duration::from_millis(250)));
    assert_eq!(http.connect_timeout, Duration::from_millis(250));
}

#[test]
fn product_builder_keeps_its_proxy_and_takes_the_exporter_deadlines() {
    {
        let mut config = config("http://127.0.0.1:9/v1/metrics".into());
        config.outbound_http = Some(
            aster_forge_http::HttpClient::builder()
                .proxy(reqwest::Proxy::all("http://127.0.0.1:3128").unwrap())
                .timeout(Duration::from_secs(50))
                .connect_timeout(Duration::from_secs(40)),
        );
        let http = HttpExporter::http_builder(&config).settings();
        HttpExporter::new(config, OtlpExportDiagnostics::default()).unwrap();
        assert_eq!(http.proxy, aster_forge_http::HttpProxySetting::Explicit);
        assert_eq!(http.timeout, Some(Duration::from_millis(250)));
        assert_eq!(http.connect_timeout, Duration::from_millis(250));
    }
}

#[test]
fn product_builder_without_a_proxy_override_keeps_system_proxies() {
    let mut config = config("http://127.0.0.1:9/v1/metrics".into());
    config.outbound_http = Some(aster_forge_http::HttpClient::builder());
    let http = HttpExporter::http_builder(&config).settings();
    HttpExporter::new(config, OtlpExportDiagnostics::default()).unwrap();
    assert_eq!(http.proxy, aster_forge_http::HttpProxySetting::System);
}

#[tokio::test]
async fn http_status_attributes_are_integers_for_completed_and_failed_streams() {
    use crate::{InfrastructureMetricsRecorder, MetricsRecorder, StreamFailure::*};
    use opentelemetry_proto::tonic::{common::v1::any_value::Value, metrics::v1::metric::Data};
    let (endpoint, received) = receiver("200 OK", Vec::new());
    let (builder, _) = MetricsProvider::builder()
        .with_resource(crate::MetricsResource {
            service_name: "example".into(),
            node_mode: "follower".into(),
            role: "worker".into(),
            ..Default::default()
        })
        .unwrap()
        .with_otlp(config(endpoint))
        .unwrap();
    let provider = builder.build().unwrap();
    let recorder = InfrastructureMetricsRecorder::new(provider.clone()).unwrap();
    recorder.record_http_request("GET", "https", "/completed", 200, 0.125);
    recorder.record_http_stream_failure("GET", "https", "/failed", 206, 0.25, Transport);
    recorder.record_http_stream_failure("GET", "http", "", 0, 0.5, Cancelled);
    provider.force_flush(Duration::from_secs(2)).await.unwrap();
    let bytes = received.join().unwrap();
    assert!(matches!(
        provider.shutdown(Duration::from_secs(2)).await,
        Err(MetricError::Shutdown)
    ));
    let request = ExportMetricsServiceRequest::decode(bytes.as_slice()).unwrap();
    let attributes = &request.resource_metrics[0]
        .resource
        .as_ref()
        .unwrap()
        .attributes;
    for (key, expected) in [
        ("service.name", "example"),
        ("aster.node.mode", "follower"),
        ("aster.role", "worker"),
    ] {
        let attribute = attributes
            .iter()
            .find(|attribute| attribute.key == key)
            .unwrap();
        assert_eq!(
            attribute.value.as_ref().unwrap().value,
            Some(Value::StringValue(expected.into()))
        );
    }
    let metric = request
        .resource_metrics
        .iter()
        .flat_map(|r| &r.scope_metrics)
        .flat_map(|s| &s.metrics)
        .find(|m| m.name == "http.server.request.duration")
        .unwrap();
    let Some(Data::Histogram(histogram)) = &metric.data else {
        panic!("HTTP duration must be a histogram");
    };
    assert_eq!(histogram.data_points.len(), 3);
    for (route, status, error) in [
        (Some("/completed"), Some(200), None),
        (Some("/failed"), Some(206), Some("other")),
        (None, None, Some("canceled")),
    ] {
        let point = histogram
            .data_points
            .iter()
            .find(|point| {
                point
                    .attributes
                    .iter()
                    .find(|a| a.key == "http.route")
                    .and_then(|a| a.value.as_ref())
                    .and_then(|v| v.value.as_ref())
                    == route.map(|r| Value::StringValue(r.into())).as_ref()
            })
            .unwrap();
        let attr = |key: &str| {
            point
                .attributes
                .iter()
                .find(|a| a.key == key)
                .and_then(|a| a.value.as_ref())
                .and_then(|v| v.value.clone())
        };
        assert_eq!(point.count, 1);
        assert_eq!(
            attr("http.response.status_code"),
            status.map(Value::IntValue)
        );
        assert_eq!(
            attr("error.type"),
            error.map(|e| Value::StringValue(e.into()))
        );
        assert_eq!(
            attr("http.request.method"),
            Some(Value::StringValue("GET".into()))
        );
    }
}

/// Equivalent spellings of an integer label (`"200"` and `"0200"`) resolve to one series:
/// one exported attribute set holding the parsed value and both observations counted.
#[cfg(feature = "backend-prometheus")]
#[tokio::test]
async fn equivalent_integer_label_spellings_share_one_series() {
    use crate::{MetricsRecorder, StreamFailure};
    let provider = crate::MetricsProvider::builder()
        .with_prometheus()
        .unwrap()
        .build()
        .unwrap();
    let recorder = crate::InfrastructureMetricsRecorder::new(provider.clone()).unwrap();
    for status in ["200", "0200"] {
        recorder.record_http_stream_failure(
            "GET",
            "https",
            "/route",
            status.parse().unwrap(),
            0.125,
            StreamFailure::Transport,
        );
    }
    let raw = provider
        .export_prometheus(Duration::from_secs(1))
        .await
        .unwrap();
    let lines: Vec<_> = raw
        .lines()
        .filter(|line| line.starts_with("http_server_request_duration_seconds_count{"))
        .collect();
    assert_eq!(lines.len(), 1, "{raw}");
    assert!(
        lines[0].contains("http_response_status_code=\"200\""),
        "{raw}"
    );
    assert!(lines[0].ends_with(" 2"), "{raw}");
    provider.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn otlp_only_and_dual_readers_export_one_cumulative_schema() {
    for pull in [false, true] {
        let (endpoint, received) = receiver("200 OK", Vec::new());
        let builder = MetricsProvider::builder();
        #[cfg(feature = "backend-prometheus")]
        let builder = if pull {
            builder.with_prometheus().unwrap()
        } else {
            builder
        };
        #[cfg(not(feature = "backend-prometheus"))]
        let _ = pull;
        let (builder, diagnostics) = builder.with_otlp(config(endpoint)).unwrap();
        let provider = builder.build().unwrap();
        let handles = provider
            .register_batch(&[
                MetricDescriptor::counter("file", "bytes", "Bytes.", &["direction"])
                    .with_unit("By"),
            ])
            .unwrap();
        let counter = ProductCounter::from_handle(handles[0].clone()).unwrap();
        counter.bind(&["ingress"]).inc(5);
        counter.bind(&["ingress"]).inc(7);
        provider.force_flush(Duration::from_secs(2)).await.unwrap();
        let request =
            ExportMetricsServiceRequest::decode(received.join().unwrap().as_slice()).unwrap();
        let metric = &request.resource_metrics[0].scope_metrics[0].metrics[0];
        assert_eq!(metric.name, "file.bytes");
        assert_eq!(metric.unit, "By");
        let Some(opentelemetry_proto::tonic::metrics::v1::metric::Data::Sum(sum)) = &metric.data
        else {
            panic!("expected sum");
        };
        assert_eq!(sum.aggregation_temporality, 2); // cumulative
        assert_eq!(
            sum.data_points[0].value,
            Some(opentelemetry_proto::tonic::metrics::v1::number_data_point::Value::AsInt(12))
        );
        assert_eq!(sum.data_points[0].attributes[0].key, "direction");
        assert_eq!(diagnostics.snapshot().successes, 1);
        #[cfg(feature = "backend-prometheus")]
        if pull {
            let output = provider
                .export_prometheus(Duration::from_secs(1))
                .await
                .unwrap();
            assert!(output.contains("file_bytes_bytes_total{direction=\"ingress\"} 12"));
            assert_eq!(
                diagnostics.snapshot().successes,
                1,
                "scraping must not push"
            );
        }
        // The server accepted one request. Shutdown's last export may fail,
        // but cannot block beyond the explicit network deadline.
        assert!(matches!(
            provider.shutdown(Duration::from_secs(2)).await,
            Err(MetricError::Shutdown)
        ));
    }
}

#[tokio::test]
async fn rejection_is_locally_observable_without_secret_details() {
    let (endpoint, received) = receiver("401 Unauthorized", b"secret remote diagnostics".to_vec());
    let cfg = config(endpoint);
    assert!(!format!("{cfg:?}").contains("static-secret"));
    let (builder, diagnostics) = MetricsProvider::builder().with_otlp(cfg).unwrap();
    let provider = builder.build().unwrap();
    let handle = provider
        .register_batch(&[MetricDescriptor::counter(
            "test",
            "events_total",
            "Events.",
            &[],
        )])
        .unwrap()
        .remove(0);
    ProductCounter::from_handle(handle)
        .unwrap()
        .bind(&[])
        .inc(1);
    let _ = provider.force_flush(Duration::from_secs(2)).await;
    received.join().unwrap();
    assert_eq!(diagnostics.snapshot().failures, 1);
    assert_eq!(diagnostics.snapshot().last_success_unix_seconds, 0);
    assert!(matches!(
        provider.shutdown(Duration::from_secs(2)).await,
        Err(MetricError::Shutdown)
    ));
}

#[test]
fn an_export_outage_warns_once_and_logs_its_recovery() {
    use aster_forge_logging::{Level, test_support::CapturedLogs};

    let exporter = HttpExporter::new(
        config("http://127.0.0.1:9/v1/metrics".into()),
        OtlpExportDiagnostics::default(),
    )
    .unwrap();
    let logs = CapturedLogs::new();
    logs.capture(|| {
        for _ in 0..4 {
            exporter.record(Err(&MetricError::Export));
        }
        exporter.record(Ok(&ExportReport::default()));
        exporter.record(Ok(&ExportReport::default()));
    });

    let events = logs.events();
    let levels: Vec<Level> = events.iter().map(|event| event.level).collect();
    assert_eq!(
        levels,
        [
            Level::Warn,
            Level::Debug,
            Level::Debug,
            Level::Debug,
            Level::Info
        ]
    );
    assert_eq!(events[0].field("error"), Some("metrics export failed"));
    assert_eq!(events[4].message, "OTLP metrics export recovered");
    assert_eq!(exporter.diagnostics.snapshot().failures, 4);
    assert_eq!(exporter.diagnostics.snapshot().successes, 2);
    assert!(!logs.text().contains("127.0.0.1"));
    assert!(!logs.text().contains("static-secret"));
}

#[tokio::test]
async fn overflowing_u64_sum_points_are_skipped_per_point_and_counted() {
    use opentelemetry_proto::tonic::metrics::v1::{
        metric::Data, number_data_point::Value as NumberValue,
    };

    let (endpoint, received) = receiver("200 OK", Vec::new());
    let (builder, diagnostics) = MetricsProvider::builder()
        .with_otlp(config(endpoint))
        .unwrap();
    let provider = builder.build().unwrap();
    let handles = provider
        .register_batch(&[
            MetricDescriptor::counter("test", "mixed", "Mixed.", &["series"]),
            MetricDescriptor::counter("test", "all_overflow", "All overflow.", &[]),
        ])
        .unwrap();
    let mixed = ProductCounter::from_handle(handles[0].clone()).unwrap();
    let limit = u64::try_from(i64::MAX).unwrap();
    mixed.bind(&["fits"]).inc(5);
    mixed.bind(&["max"]).inc(limit);
    mixed.bind(&["over"]).inc(limit + 1);
    mixed.bind(&["max_u64"]).inc(u64::MAX);
    ProductCounter::from_handle(handles[1].clone())
        .unwrap()
        .bind(&[])
        .inc(u64::MAX);

    provider
        .force_flush(Duration::from_secs(2))
        .await
        .expect("one out-of-range point must not fail the snapshot");
    let bytes = received.join().unwrap();
    let snapshot = diagnostics.snapshot();
    assert_eq!(snapshot.successes, 1);
    assert_eq!(snapshot.failures, 0);
    assert_eq!(snapshot.dropped_data_points, 3);
    assert!(matches!(
        provider.shutdown(Duration::from_secs(2)).await,
        Err(MetricError::Shutdown)
    ));

    let request = ExportMetricsServiceRequest::decode(bytes.as_slice()).unwrap();
    let metrics: Vec<_> = request
        .resource_metrics
        .iter()
        .flat_map(|resource| &resource.scope_metrics)
        .flat_map(|scope| &scope.metrics)
        .collect();
    assert!(
        metrics
            .iter()
            .all(|metric| metric.name != "test.all_overflow"),
        "a metric left without data points is omitted"
    );
    let metric = metrics
        .iter()
        .find(|metric| metric.name == "test.mixed")
        .expect("the mixed metric is exported");
    let Some(Data::Sum(sum)) = &metric.data else {
        panic!("expected a sum");
    };
    let mut points: Vec<(String, Option<i64>)> = sum
        .data_points
        .iter()
        .map(|point| {
            let series = point
                .attributes
                .iter()
                .find(|attribute| attribute.key == "series")
                .and_then(|attribute| attribute.value.as_ref())
                .and_then(|value| match value.value.as_ref() {
                    Some(
                        opentelemetry_proto::tonic::common::v1::any_value::Value::StringValue(
                            series,
                        ),
                    ) => Some(series.clone()),
                    _ => None,
                })
                .unwrap_or_default();
            let value = match point.value.as_ref() {
                Some(NumberValue::AsInt(value)) => Some(*value),
                _ => None,
            };
            (series, value)
        })
        .collect();
    points.sort();
    assert_eq!(
        points,
        vec![
            ("fits".to_owned(), Some(5)),
            ("max".to_owned(), Some(i64::MAX)),
        ]
    );
}

#[test]
fn skipped_out_of_range_data_points_warn_once_and_log_their_recovery() {
    use aster_forge_logging::{Level, test_support::CapturedLogs};

    let exporter = HttpExporter::new(
        config("http://127.0.0.1:9/v1/metrics".into()),
        OtlpExportDiagnostics::default(),
    )
    .unwrap();
    let logs = CapturedLogs::new();
    logs.capture(|| {
        for _ in 0..2 {
            exporter.record(Ok(&ExportReport {
                dropped_data_points: 3,
            }));
        }
        exporter.record(Ok(&ExportReport::default()));
        exporter.record(Ok(&ExportReport::default()));
    });

    let events = logs.events();
    let levels: Vec<Level> = events.iter().map(|event| event.level).collect();
    assert_eq!(levels, [Level::Warn, Level::Debug, Level::Info]);
    assert_eq!(events[0].field("dropped_data_points"), Some("3"));
    assert_eq!(
        events[2].message,
        "OTLP metrics export no longer skips out-of-range data points"
    );
    let snapshot = exporter.diagnostics.snapshot();
    assert_eq!(snapshot.successes, 4);
    assert_eq!(snapshot.failures, 0);
    assert_eq!(snapshot.dropped_data_points, 6);
}

#[test]
fn configuration_errors_are_redacted_and_bounded() {
    let mut cfg = config("https://user:secret@collector.invalid/v1/metrics".into());
    assert!(matches!(
        cfg.validate(),
        Err(MetricError::InvalidConfiguration {
            field: "observability.otlp_metrics.endpoint",
            problem: MetricConfigProblem::NotPlainEndpoint,
        })
    ));
    assert!(!cfg.validate().unwrap_err().to_string().contains("secret"));
    cfg.endpoint = "http://127.0.0.1:4318/v1/metrics".into();
    cfg.headers.insert("content-type".into(), "bad".into());
    assert!(cfg.validate().is_err());
    cfg.headers.remove("content-type");
    cfg.timeout = Duration::ZERO;
    assert!(cfg.validate().is_err());
}
#[test]
fn transport_rejects_partial_success_malformed_oversized_and_redirect_responses() {
    use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsPartialSuccess;
    let partial = ExportMetricsServiceResponse {
        partial_success: Some(ExportMetricsPartialSuccess {
            rejected_data_points: 1,
            error_message: "remote-secret".into(),
        }),
    }
    .encode_to_vec();
    for (status, response, limit) in [
        ("200 OK", partial, 1024),
        ("200 OK", vec![0xff], 1024),
        ("200 OK", vec![0; 1025], 1024),
        ("307 Temporary Redirect", Vec::new(), 1024),
    ] {
        let (endpoint, received) = receiver(status, response);
        let mut config = config(endpoint);
        config.max_response_bytes = limit;
        let exporter = HttpExporter::new(config, OtlpExportDiagnostics::default()).unwrap();
        assert!(matches!(
            exporter.send(&ResourceMetrics::default()),
            Err(MetricError::Export)
        ));
        received.join().unwrap();
    }
}

/// The collector is unresponsive by construction: the listener stays bound, so the kernel
/// completes the TCP handshake and queues the connection, but nothing ever accepts, reads or
/// answers it. No server thread or sleep decides when the collector gives up, so the export
/// can only return through its own deadline. The send runs on its own thread and the test
/// waits for it with a bound of its own: an exporter that loses its deadline fails here
/// instead of hanging. Dropping the listener (also on that failure's unwind) resets the
/// queued connection, which releases a send still waiting.
#[test]
fn unresponsive_collector_is_bounded_by_the_explicit_network_timeout() {
    const EXPORT_TIMEOUT: Duration = Duration::from_millis(100);
    const TEST_BOUND: Duration = Duration::from_secs(10);
    let collector = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut config = config(format!(
        "http://{}/v1/metrics",
        collector.local_addr().unwrap()
    ));
    config.timeout = EXPORT_TIMEOUT;
    let exporter = HttpExporter::new(config, OtlpExportDiagnostics::default()).unwrap();
    let (done, outcome) = std::sync::mpsc::channel();
    let client = std::thread::spawn(move || {
        let start = std::time::Instant::now();
        let result = exporter.send(&ResourceMetrics::default());
        let _ = done.send((result, start.elapsed()));
    });
    let (result, elapsed) = outcome.recv_timeout(TEST_BOUND).unwrap_or_else(|error| {
        panic!("the export did not return within {TEST_BOUND:?} ({error}): no deadline applies")
    });
    assert!(matches!(result, Err(MetricError::Export)));
    assert!(
        elapsed >= EXPORT_TIMEOUT,
        "the export failed after {elapsed:?}, before its {EXPORT_TIMEOUT:?} deadline, so \
         something other than the deadline ended it"
    );
    client.join().unwrap();
    drop(collector);
}

/// The encoded size of a non-empty snapshot is known before sending. A request exactly at the
/// limit is sent; one byte over is refused without sending, recorded in diagnostics, and named
/// at the WARN edge with both sizes.
#[test]
fn an_oversized_request_records_its_size_and_warns_at_the_edge() {
    use aster_forge_logging::{Level, test_support::CapturedLogs};

    let metrics = ResourceMetrics::default();
    let (request, _) = build_request(&metrics);
    let encoded = request.encoded_len();
    assert!(
        encoded > 0,
        "the resource message makes the request non-empty"
    );

    // Exactly at the limit: the request is sent and succeeds.
    let (endpoint, received) = receiver("200 OK", Vec::new());
    let mut fits = config(endpoint);
    fits.max_request_bytes = encoded;
    let exporter = HttpExporter::new(fits, OtlpExportDiagnostics::default()).unwrap();
    let report = exporter
        .send(&metrics)
        .expect("a request at the limit is sent");
    received.join().unwrap();
    exporter.record(Ok(&report));
    let encoded_u64 = u64::try_from(encoded).unwrap();
    assert_eq!(
        exporter.diagnostics.snapshot().last_request_bytes,
        encoded_u64
    );
    assert_eq!(exporter.diagnostics.snapshot().successes, 1);

    // One byte over: nothing is sent, the size and limit are recorded, and the edge warns once.
    let mut oversized = config("http://127.0.0.1:9/v1/metrics".into());
    oversized.max_request_bytes = encoded - 1;
    let exporter = HttpExporter::new(oversized, OtlpExportDiagnostics::default()).unwrap();
    let logs = CapturedLogs::new();
    logs.capture(|| {
        for _ in 0..3 {
            let result = exporter.send(&metrics);
            assert!(matches!(result, Err(MetricError::Export)));
            exporter.record(result.as_ref());
        }
    });
    let events = logs.events();
    let levels: Vec<Level> = events.iter().map(|event| event.level).collect();
    assert_eq!(levels, [Level::Warn, Level::Debug, Level::Debug]);
    assert_eq!(
        events[0].message,
        "OTLP metrics export request exceeds max_request_bytes; the snapshot was not sent"
    );
    let bytes = encoded.to_string();
    let limit = (encoded - 1).to_string();
    assert_eq!(events[0].field("request_bytes"), Some(bytes.as_str()));
    assert_eq!(events[0].field("max_request_bytes"), Some(limit.as_str()));
    assert_eq!(events[0].field("error"), Some("metrics export failed"));
    let snapshot = exporter.diagnostics.snapshot();
    assert_eq!(snapshot.last_request_bytes, encoded_u64);
    assert_eq!(snapshot.successes, 0);
    assert_eq!(snapshot.failures, 3);
    assert_eq!(snapshot.consecutive_failures, 3);
}

/// An outage that keeps repeating gets one escalation WARN at the threshold (permanent oversized
/// snapshots and collector rejections included) and a growing counter; a success resets both.
#[test]
fn repeated_failures_escalate_once_and_reset_after_success() {
    use aster_forge_logging::{Level, test_support::CapturedLogs};

    let exporter = HttpExporter::new(
        config("http://127.0.0.1:9/v1/metrics".into()),
        OtlpExportDiagnostics::default(),
    )
    .unwrap();
    let logs = CapturedLogs::new();
    let threshold = usize::try_from(FAILURE_ESCALATION_AFTER).unwrap();
    let threshold_text = FAILURE_ESCALATION_AFTER.to_string();
    logs.capture(|| {
        for _ in 0..threshold {
            exporter.record(Err(&MetricError::Export));
        }
        assert_eq!(
            exporter.diagnostics.snapshot().consecutive_failures,
            FAILURE_ESCALATION_AFTER
        );
        exporter.record(Ok(&ExportReport::default()));
        for _ in 0..5 {
            exporter.record(Err(&MetricError::Export));
        }
        exporter.record(Ok(&ExportReport::default()));
    });
    let events = logs.events();
    let levels: Vec<Level> = events.iter().map(|event| event.level).collect();
    let mut expected = vec![Level::Warn];
    expected.extend(std::iter::repeat_n(Level::Debug, threshold - 2));
    expected.push(Level::Warn);
    expected.push(Level::Info);
    expected.push(Level::Warn);
    expected.extend(std::iter::repeat_n(Level::Debug, 4));
    expected.push(Level::Info);
    assert_eq!(levels, expected);
    let escalation = events
        .iter()
        .find(|event| {
            event.message == "OTLP metrics export keeps failing; snapshots are still rejected"
        })
        .expect("the threshold emits one escalation");
    assert_eq!(escalation.level, Level::Warn);
    assert_eq!(
        escalation.field("consecutive_failures"),
        Some(threshold_text.as_str())
    );
    assert_eq!(escalation.field("error"), Some("metrics export failed"));
    let snapshot = exporter.diagnostics.snapshot();
    assert_eq!(snapshot.failures, u64::try_from(threshold + 5).unwrap());
    assert_eq!(snapshot.successes, 2);
    assert_eq!(snapshot.consecutive_failures, 0);
}

/// The documented 1 s lower bound on the interval is what keeps `FailureEdge`'s lack of
/// hysteresis to at most one WARN/INFO pair per second; both interval bounds reject one step out.
#[test]
fn interval_bounds_support_the_failure_edge_cadence() {
    let mut cfg = config("http://127.0.0.1:9/v1/metrics".into());
    for rejected in [
        Duration::from_millis(999),
        Duration::from_hours(1) + Duration::from_secs(1),
    ] {
        cfg.interval = rejected;
        assert!(
            matches!(
                cfg.validate(),
                Err(MetricError::InvalidConfiguration {
                    field: "observability.otlp_metrics.interval",
                    problem: MetricConfigProblem::IntervalOutOfRange,
                })
            ),
            "{rejected:?}"
        );
    }
    for accepted in [Duration::from_secs(1), Duration::from_hours(1)] {
        cfg.interval = accepted;
        assert!(cfg.validate().is_ok(), "{accepted:?}");
    }
}
