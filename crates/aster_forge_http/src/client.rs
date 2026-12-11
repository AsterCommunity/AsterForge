//! Execution and observation mechanics; the product owns client policy.
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Completion of the request exchange through response headers, not body EOF.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpOutcome {
    /// The exchange reached response headers.
    Response,
    /// The exchange failed before response headers, classified like the transport error it
    /// returned ([`HttpTransportError::kind`](crate::HttpTransportError::kind)).
    Failed(crate::HttpTransportKind),
    /// The caller cancelled or dropped the request before completion.
    Cancelled,
}

/// Deliberately excludes URL, headers, credentials and response bodies.
#[derive(Clone, Debug)]
pub struct HttpObservation {
    /// Request method of the exchange.
    pub method: reqwest::Method,
    /// Response status code when response headers were reached.
    pub status: Option<u16>,
    /// Terminal classification of the exchange.
    pub outcome: HttpOutcome,
    /// Wall-clock time from dispatch to the terminal event.
    pub duration: Duration,
}

/// Product-owned, non-blocking telemetry sink. Implementations must not panic.
pub trait HttpObserver: Send + Sync {
    /// Consume one completed or cancelled exchange without blocking the transport.
    fn observe(&self, observation: HttpObservation);
}

/// A caller-owned handle to a shared connection pool and observation boundary.
///
/// [`Clone::clone`] is cheap: it shares the underlying reqwest client, connection pool,
/// transport configuration and observer. It does **not** copy connections or build a new pool.
/// Inject a clone into each service/session once; no additional `Arc<HttpClient>` is needed.
/// Each [`HttpClientBuilder::build`](crate::HttpClientBuilder::build) creates an independent
/// pool: use separate builds for different TLS trust, proxy or connection policies.
/// Credentials, per-session User-Agent and deadlines belong on individual requests.
/// No deref or raw-client accessor: request builders cannot bypass execution.
///
/// The builder is the only construction point (#615): an arbitrary `reqwest::Client`, which may
/// follow redirects or retry, cannot become an `HttpClient`. Each snippet below is well-formed
/// except for the one boundary it proves, and fails with that boundary's error code (checked on
/// the MSRV, #678): no conversion from a `reqwest::Client`,
///
/// ```compile_fail,E0277
/// let client: aster_forge_http::HttpClient = reqwest::Client::new().into();
/// ```
///
/// the builder's constructor is crate-private,
///
/// ```compile_fail,E0624
/// let client = aster_forge_http::HttpClient::built(reqwest::Client::new(), None);
/// ```
///
/// and the fields are private.
///
/// ```compile_fail,E0451
/// let client = aster_forge_http::HttpClient {
///     client: reqwest::Client::new(),
///     observer: None,
///     ..todo!()
/// };
/// ```
#[derive(Clone)]
pub struct HttpClient {
    client: reqwest::Client,
    observer: Option<Arc<dyn HttpObserver>>,
}

impl std::fmt::Debug for HttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpClient").finish_non_exhaustive()
    }
}

impl HttpClient {
    /// Safe shared defaults; product overrides are explicit. The builder is the only way to get
    /// an `HttpClient`, so every client has its guarantees (no redirects, no automatic retries).
    pub fn builder() -> super::HttpClientBuilder {
        super::HttpClientBuilder::default()
    }

    /// The client [`HttpClientBuilder::build`](crate::HttpClientBuilder::build) made from `client`.
    pub(crate) fn built(client: reqwest::Client, observer: Option<Arc<dyn HttpObserver>>) -> Self {
        Self { client, observer }
    }

    /// Prepare a method/URL request whose execution stays bound to this pool and observer.
    pub fn request(
        &self,
        method: reqwest::Method,
        url: impl reqwest::IntoUrl,
    ) -> HttpRequestBuilder {
        HttpRequestBuilder {
            client: self.clone(),
            builder: self.client.request(method, url),
        }
    }

    /// Prepare GET without consuming a response body or following redirects.
    pub fn get(&self, url: impl reqwest::IntoUrl) -> HttpRequestBuilder {
        self.request(reqwest::Method::GET, url)
    }
    /// Prepare POST; protocol code owns retry and body replay decisions.
    pub fn post(&self, url: impl reqwest::IntoUrl) -> HttpRequestBuilder {
        self.request(reqwest::Method::POST, url)
    }
    /// Prepare PUT while keeping provider signing and body ownership at the caller.
    pub fn put(&self, url: impl reqwest::IntoUrl) -> HttpRequestBuilder {
        self.request(reqwest::Method::PUT, url)
    }
    /// Prepare DELETE without adding retries for a potentially mutating operation.
    pub fn delete(&self, url: impl reqwest::IntoUrl) -> HttpRequestBuilder {
        self.request(reqwest::Method::DELETE, url)
    }
    /// Prepare HEAD, preserving the method for signed metadata probes.
    pub fn head(&self, url: impl reqwest::IntoUrl) -> HttpRequestBuilder {
        self.request(reqwest::Method::HEAD, url)
    }
    /// Prepare PATCH without transforming the protocol payload.
    pub fn patch(&self, url: impl reqwest::IntoUrl) -> HttpRequestBuilder {
        self.request(reqwest::Method::PATCH, url)
    }

    /// Executes the exact request, including caller-signed headers and streaming body.
    ///
    /// # Errors
    /// Returns the underlying transport error without reserializing the request.
    pub async fn execute(
        &self,
        request: reqwest::Request,
    ) -> Result<reqwest::Response, reqwest::Error> {
        let mut guard = ObservationGuard {
            observer: self.observer.clone(),
            observation: HttpObservation {
                method: request.method().clone(),
                status: None,
                outcome: HttpOutcome::Cancelled,
                duration: Duration::ZERO,
            },
            started: Instant::now(),
        };
        let result = self.client.execute(request).await;
        match &result {
            Ok(response) => {
                guard.observation.status = Some(response.status().as_u16());
                guard.observation.outcome = HttpOutcome::Response;
            }
            Err(error) => {
                guard.observation.outcome =
                    HttpOutcome::Failed(crate::HttpTransportKind::of(error));
            }
        }
        result
    }
}

struct ObservationGuard {
    observer: Option<Arc<dyn HttpObserver>>,
    observation: HttpObservation,
    started: Instant,
}
impl Drop for ObservationGuard {
    fn drop(&mut self) {
        if let Some(observer) = &self.observer {
            self.observation.duration = self.started.elapsed();
            observer.observe(self.observation.clone());
        }
    }
}

/// Request preparation stays compatible with reqwest; sending always returns to `HttpClient`.
#[derive(Debug)]
#[must_use]
pub struct HttpRequestBuilder {
    client: HttpClient,
    builder: reqwest::RequestBuilder,
}
impl HttpRequestBuilder {
    /// Add one request header; invalid names/values become a build error before network I/O.
    pub fn header<K, V>(mut self, key: K, value: V) -> Self
    where
        reqwest::header::HeaderName: TryFrom<K>,
        <reqwest::header::HeaderName as TryFrom<K>>::Error: Into<http::Error>,
        reqwest::header::HeaderValue: TryFrom<V>,
        <reqwest::header::HeaderValue as TryFrom<V>>::Error: Into<http::Error>,
    {
        self.builder = self.builder.header(key, value);
        self
    }
    /// Merge request-specific headers without installing cross-request credentials.
    pub fn headers(mut self, headers: reqwest::header::HeaderMap) -> Self {
        self.builder = self.builder.headers(headers);
        self
    }
    /// Attach bytes or a streaming body without buffering or changing its size hint.
    pub fn body(mut self, body: impl Into<reqwest::Body>) -> Self {
        self.builder = self.builder.body(body);
        self
    }
    /// Encode JSON using reqwest and set its content type without a second serialization pass.
    #[cfg(feature = "json")]
    pub fn json<T: serde::Serialize + ?Sized>(mut self, value: &T) -> Self {
        self.builder = self.builder.json(value);
        self
    }
    /// Encode a protocol form using reqwest URL encoding and content type rules.
    #[cfg(feature = "form")]
    pub fn form<T: serde::Serialize + ?Sized>(mut self, value: &T) -> Self {
        self.builder = self.builder.form(value);
        self
    }
    /// Append encoded query pairs before the caller builds and signs the final URL.
    #[cfg(feature = "query")]
    pub fn query<T: serde::Serialize + ?Sized>(mut self, value: &T) -> Self {
        self.builder = self.builder.query(value);
        self
    }
    /// Attach a streamed multipart form with reqwest-owned boundary framing.
    #[cfg(feature = "multipart")]
    pub fn multipart(mut self, form: reqwest::multipart::Form) -> Self {
        self.builder = self.builder.multipart(form);
        self
    }
    /// Add an authorization header to this request only, never the shared pool.
    pub fn bearer_auth(mut self, token: impl std::fmt::Display) -> Self {
        self.builder = self.builder.bearer_auth(token);
        self
    }
    /// Encode request-scoped Basic authorization using reqwest semantics.
    pub fn basic_auth<U: std::fmt::Display, P: std::fmt::Display>(
        mut self,
        username: U,
        password: Option<P>,
    ) -> Self {
        self.builder = self.builder.basic_auth(username, password);
        self
    }
    /// Override the pool total deadline for this exchange, including its response body.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.builder = self.builder.timeout(timeout);
        self
    }
    /// Select the request HTTP version without changing provider headers.
    pub fn version(mut self, version: http::Version) -> Self {
        self.builder = self.builder.version(version);
        self
    }
    /// Clone a replayable request while retaining its pool/observer; streamed bodies return None.
    pub fn try_clone(&self) -> Option<Self> {
        Some(Self {
            client: self.client.clone(),
            builder: self.builder.try_clone()?,
        })
    }

    /// Exposes the prepared request for protocol signing, never the underlying client.
    /// # Errors
    /// Returns reqwest's request preparation error.
    pub fn build(self) -> Result<reqwest::Request, reqwest::Error> {
        self.builder.build()
    }

    /// Build and execute through the same observation boundary as signed requests.
    /// # Errors
    /// Returns request preparation or transport errors.
    pub async fn send(self) -> Result<reqwest::Response, reqwest::Error> {
        self.client.execute(self.builder.build()?).await
    }
}
