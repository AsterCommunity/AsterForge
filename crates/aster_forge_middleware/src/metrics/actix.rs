//! HTTP request metrics middleware for Actix Web services.
//!
//! The middleware reads a shared [`aster_forge_metrics::SharedMetricsRecorder`] from Actix app
//! data, records one HTTP request metric per successful or failed downstream service call, and
//! omits unknown routes while preserving matched route templates.

use std::rc::Rc;
use std::{
    pin::Pin,
    task::{Context, Poll},
};

use actix_web::{
    Error,
    dev::{Service, ServiceRequest, ServiceResponse, Transform, forward_ready},
    web,
};
use futures::future::{LocalBoxFuture, Ready, ok};

use aster_forge_metrics::{MetricsRecorder, SharedMetricsRecorder};

/// Actix middleware that records request duration and status into the shared metrics recorder.
pub struct MetricsMiddleware;

impl<S, B> Transform<S, ServiceRequest> for MetricsMiddleware
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    B: actix_web::body::MessageBody + 'static,
{
    type Response = ServiceResponse<ObservedBody<B>>;
    type Error = Error;
    type InitError = ();
    type Transform = MetricsService<S>;
    type Future = Ready<Result<Self::Transform, Self::InitError>>;

    fn new_transform(&self, service: S) -> Self::Future {
        ok(MetricsService {
            service: Rc::new(service),
        })
    }
}

/// Service wrapper installed by [`MetricsMiddleware`].
pub struct MetricsService<S> {
    service: Rc<S>,
}

impl<S, B> Service<ServiceRequest> for MetricsService<S>
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    B: actix_web::body::MessageBody + 'static,
{
    type Response = ServiceResponse<ObservedBody<B>>;
    type Error = Error;
    type Future = LocalBoxFuture<'static, Result<Self::Response, Self::Error>>;

    forward_ready!(service);

    fn call(&self, req: ServiceRequest) -> Self::Future {
        let svc = self.service.clone();
        let metrics = request_metrics(&req);

        if !metrics.enabled() {
            return Box::pin(async move {
                svc.call(req).await.map(|response| {
                    response.map_body(|_, body| ObservedBody {
                        inner: Box::pin(body),
                        guard: None,
                        remaining: None,
                    })
                })
            });
        }
        if matches!(
            req.path(),
            "/health"
                | "/health/live"
                | "/health/ready"
                | "/health/metrics"
                | "/metrics"
                | "/ready"
                | "/live"
        ) {
            return Box::pin(async move {
                svc.call(req).await.map(|response| {
                    response.map_body(|_, body| ObservedBody {
                        inner: Box::pin(body),
                        guard: None,
                        remaining: None,
                    })
                })
            });
        }

        let method = req.method().clone();
        let is_head = method == actix_web::http::Method::HEAD;
        let route = route_label(&req);
        let mut active = aster_forge_metrics::HttpRequestGuard::new(
            metrics.clone(),
            method.as_str(),
            if req.app_config().secure() {
                "https"
            } else {
                "http"
            },
        );

        Box::pin(async move {
            match svc.call(req).await {
                Ok(response) => {
                    let matched = response.request().match_pattern().unwrap_or_default();
                    active.response(matched, response.status().as_u16());
                    Ok(response.map_body(move |_, body| {
                        if is_head
                            || matches!(
                                body.size(),
                                actix_web::body::BodySize::None
                                    | actix_web::body::BodySize::Sized(0)
                            )
                        {
                            active.finish();
                        }
                        let remaining = match body.size() {
                            actix_web::body::BodySize::Sized(length) => Some(length),
                            actix_web::body::BodySize::None | actix_web::body::BodySize::Stream => {
                                None
                            }
                        };
                        ObservedBody {
                            inner: Box::pin(body),
                            guard: Some(active),
                            remaining,
                        }
                    }))
                }
                Err(error) => {
                    active.response(route, error.as_response_error().status_code().as_u16());
                    active.finish();
                    Err(error)
                }
            }
        })
    }
}

/// Response body keeps the request observation alive through EOF, error or drop.
pub struct ObservedBody<B> {
    inner: Pin<Box<B>>,
    guard: Option<aster_forge_metrics::HttpRequestGuard>,
    remaining: Option<u64>,
}
impl<B: actix_web::body::MessageBody> actix_web::body::MessageBody for ObservedBody<B> {
    type Error = B::Error;
    fn size(&self) -> actix_web::body::BodySize {
        self.inner.size()
    }
    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<actix_web::web::Bytes, Self::Error>>> {
        let result = self.inner.as_mut().poll_next(cx);
        if let Poll::Ready(Some(Ok(bytes))) = &result
            && let Some(remaining) = &mut self.remaining
        {
            *remaining = remaining.saturating_sub(bytes.len() as u64);
            if *remaining == 0
                && let Some(mut guard) = self.guard.take()
            {
                guard.finish();
            }
        }
        if matches!(&result, Poll::Ready(None | Some(Err(_))))
            && let Some(mut guard) = self.guard.take()
        {
            if matches!(&result, Poll::Ready(Some(Err(_)))) {
                guard.fail();
            } else {
                guard.finish();
            }
        }
        result
    }
}

fn request_metrics(req: &ServiceRequest) -> SharedMetricsRecorder {
    if let Some(metrics) = req.app_data::<web::Data<dyn MetricsRecorder>>() {
        return metrics.clone().into_inner();
    }

    req.app_data::<web::Data<SharedMetricsRecorder>>()
        .map_or_else(aster_forge_metrics::NoopMetrics::arc, |data| {
            data.get_ref().clone()
        })
}

fn route_label(req: &ServiceRequest) -> String {
    req.match_pattern().unwrap_or_default()
}

#[cfg(test)]
mod tests;
