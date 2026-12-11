#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
#[actix_web::test]
async fn head_response_completes_without_polling_or_canceling_application_body() {
    let metrics = RecordingMetrics::enabled();
    let app = actix_test::init_service(
        App::new()
            .app_data(web::Data::new(metrics.shared()))
            .wrap(MetricsMiddleware)
            .route(
                "/head",
                web::head().to(|| async {
                    HttpResponse::Ok()
                        .streaming(futures::stream::pending::<Result<web::Bytes, std::io::Error>>())
                }),
            ),
    )
    .await;
    let response = actix_test::call_service(
        &app,
        actix_test::TestRequest::default()
            .method(actix_web::http::Method::HEAD)
            .uri("/head")
            .to_request(),
    )
    .await;
    drop(response);
    assert_eq!(metrics.active_requests(), 0);
    assert!(
        metrics.stream_failures().is_empty(),
        "HEAD is completed even when its body is discarded"
    );
    let records = metrics.records();
    assert_eq!(records.len(), 1);
    assert_eq!(
        (
            records[0].method.as_str(),
            records[0].route.as_str(),
            records[0].status
        ),
        ("HEAD", "/head", 200)
    );
}

#[actix_web::test]
async fn streaming_response_is_counted_at_eof_or_drop_and_probes_are_excluded() {
    use futures::{StreamExt, stream};
    let metrics = RecordingMetrics::enabled();
    let app = actix_test::init_service(
        App::new()
            .app_data(web::Data::new(metrics.shared()))
            .wrap(MetricsMiddleware)
            .route(
                "/stream/{id}",
                web::get().to(|| async {
                    HttpResponse::Ok().streaming(
                        stream::iter([Ok::<_, std::io::Error>(web::Bytes::from_static(b"part"))])
                            .chain(stream::pending()),
                    )
                }),
            )
            .route(
                "/complete",
                web::get().to(|| async { HttpResponse::Ok().body("done") }),
            )
            .route(
                "/health/ready",
                web::get().to(|| async { HttpResponse::Ok().finish() }),
            ),
    )
    .await;
    let response = actix_test::call_service(
        &app,
        actix_test::TestRequest::get()
            .uri("/stream/42")
            .to_request(),
    )
    .await;
    assert_eq!(metrics.records(), []);
    assert_eq!(metrics.active_requests(), 1);
    drop(response);
    assert_eq!(metrics.records().len(), 1);
    assert_eq!(
        metrics.stream_failures(),
        vec![aster_forge_metrics::StreamFailure::Cancelled]
    );
    assert_eq!(metrics.active_requests(), 0);
    assert_eq!(metrics.records()[0].route, "/stream/{id}");
    let response = actix_test::call_service(
        &app,
        actix_test::TestRequest::get().uri("/complete").to_request(),
    )
    .await;
    assert_eq!(metrics.records().len(), 1);
    assert_eq!(actix_test::read_body(response).await, "done");
    assert_eq!(metrics.records().len(), 2);
    assert_eq!(
        metrics.stream_failures(),
        vec![aster_forge_metrics::StreamFailure::Cancelled]
    );
    assert_eq!(metrics.active_requests(), 0);
    let response = actix_test::call_service(
        &app,
        actix_test::TestRequest::get()
            .uri("/health/ready")
            .to_request(),
    )
    .await;
    drop(response);
    assert_eq!(metrics.records().len(), 2);
}

use crate::test_support::RecordingMetrics;
use actix_web::{App, HttpResponse, error, test as actix_test, web};
use aster_forge_metrics::MetricsRecorder;

use super::{MetricsMiddleware, route_label};

#[test]
fn unmatched_route_groups_unknown_paths() {
    let api = actix_test::TestRequest::get()
        .uri("/api/v1/missing")
        .to_srv_request();
    let health = actix_test::TestRequest::get()
        .uri("/health/full")
        .to_srv_request();
    let other = actix_test::TestRequest::get()
        .uri("/missing")
        .to_srv_request();

    assert_eq!(route_label(&api), "");
    assert_eq!(route_label(&health), "");
    assert_eq!(route_label(&other), "");
}

#[actix_web::test]
async fn middleware_records_successful_requests_when_metrics_are_enabled() {
    let metrics = RecordingMetrics::enabled();
    let app = actix_test::init_service(
        App::new()
            .app_data(web::Data::new(metrics.shared()))
            .wrap(MetricsMiddleware)
            .route(
                "/api/v1/profiles/{id}",
                web::get().to(|| async { HttpResponse::Created().finish() }),
            ),
    )
    .await;

    let req = actix_test::TestRequest::get()
        .uri("/api/v1/profiles/42")
        .to_request();
    let resp = actix_test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    let records = metrics.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].method, "GET");
    assert_eq!(records[0].route, "/api/v1/profiles/{id}");
    assert_eq!(records[0].status, 201);
    assert!(records[0].duration_seconds >= 0.0);
}

#[actix_web::test]
async fn middleware_accepts_single_arc_trait_object_app_data() {
    let metrics = RecordingMetrics::enabled();
    let shared = web::Data::<dyn MetricsRecorder>::from(metrics.shared());
    let app = actix_test::init_service(App::new().app_data(shared).wrap(MetricsMiddleware).route(
        "/api/v1/profiles/{id}",
        web::get().to(|| async { HttpResponse::Accepted().finish() }),
    ))
    .await;

    let req = actix_test::TestRequest::get()
        .uri("/api/v1/profiles/42")
        .to_request();
    let resp = actix_test::call_service(&app, req).await;
    assert_eq!(resp.status(), 202);

    let records = metrics.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].route, "/api/v1/profiles/{id}");
    assert_eq!(records[0].status, 202);
}

#[actix_web::test]
async fn middleware_records_error_responses_when_metrics_are_enabled() {
    let metrics = RecordingMetrics::enabled();
    let app = actix_test::init_service(
        App::new()
            .app_data(web::Data::new(metrics.shared()))
            .wrap(MetricsMiddleware)
            .route(
                "/api/v1/fails",
                web::get()
                    .to(|| async { Err::<HttpResponse, _>(error::ErrorBadRequest("bad request")) }),
            ),
    )
    .await;

    let req = actix_test::TestRequest::get()
        .uri("/api/v1/fails")
        .to_request();
    let resp = actix_test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);
    let _body = actix_test::read_body(resp).await;

    let records = metrics.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].method, "GET");
    assert_eq!(records[0].route, "/api/v1/fails");
    assert_eq!(records[0].status, 400);
}

#[actix_web::test]
async fn middleware_skips_recording_when_metrics_are_disabled() {
    let metrics = RecordingMetrics::disabled();
    let app = actix_test::init_service(
        App::new()
            .app_data(web::Data::new(metrics.shared()))
            .wrap(MetricsMiddleware)
            .route(
                "/health",
                web::get().to(|| async { HttpResponse::Ok().finish() }),
            ),
    )
    .await;

    let req = actix_test::TestRequest::get().uri("/health").to_request();
    assert_eq!(actix_test::call_service(&app, req).await.status(), 200);
    assert_eq!(
        metrics.records(),
        [] as [crate::test_support::HttpMetricRecord; 0]
    );
}
