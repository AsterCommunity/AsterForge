//! The only reqwest pool construction point. No arbitrary redirect/TLS bypass hooks.
use crate::{HttpClient, HttpObserver};
use std::{net::SocketAddr, sync::Arc, time::Duration};

/// Product-neutral client assembly. Redirects and automatic retries are always disabled.
/// Transport retries and protocol redirects must be explicitly implemented by the caller.
///
/// Cloning copies the configuration; every build creates its own connection pool.
#[must_use]
#[derive(Clone)]
pub struct HttpClientBuilder {
    user_agent: String,
    connect_timeout: Duration,
    read_timeout: Option<Duration>,
    timeout: Option<Duration>,
    idle_timeout: Duration,
    idle_per_host: usize,
    proxy: ProxyPolicy,
    #[cfg(any(
        feature = "rustls-aws-lc-rs",
        feature = "rustls-ring",
        feature = "native-tls"
    ))]
    roots: Vec<reqwest::Certificate>,
    pinned: Vec<(String, Vec<SocketAddr>)>,
    observer: Option<Arc<dyn HttpObserver>>,
}
#[derive(Clone)]
enum ProxyPolicy {
    System,
    Disabled,
    Explicit(Box<reqwest::Proxy>),
}
impl Default for HttpClientBuilder {
    fn default() -> Self {
        Self {
            user_agent: concat!("aster_forge_http/", env!("CARGO_PKG_VERSION")).into(),
            connect_timeout: Duration::from_secs(5),
            read_timeout: Some(Duration::from_secs(30)),
            timeout: Some(Duration::from_secs(30)),
            idle_timeout: Duration::from_secs(90),
            idle_per_host: 8,
            proxy: ProxyPolicy::System,
            #[cfg(any(
                feature = "rustls-aws-lc-rs",
                feature = "rustls-ring",
                feature = "native-tls"
            ))]
            roots: Vec::new(),
            pinned: Vec::new(),
            observer: None,
        }
    }
}
/// Why [`HttpClientBuilder::build`] or [`HttpClientBuilder::build_blocking`] made no client.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum HttpClientBuildError {
    /// reqwest rejected the client configuration; its error is the source.
    #[error("the HTTP client could not be configured")]
    Transport(#[source] reqwest::Error),
}

/// Where a client sends requests, as configured on an [`HttpClientBuilder`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum HttpProxySetting {
    /// Proxies from the environment (`HTTP_PROXY`, `HTTPS_PROXY`, `NO_PROXY`).
    System,
    /// Direct connections only.
    Disabled,
    /// One explicitly configured proxy; environment proxies are ignored.
    Explicit,
}

/// A read-only view of an [`HttpClientBuilder`]'s connection settings, so a component that
/// receives a builder from the product can state and test what it changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct HttpClientSettings {
    /// Connection establishment bound.
    pub connect_timeout: Duration,
    /// Idle-read bound, if any.
    pub read_timeout: Option<Duration>,
    /// Whole-exchange deadline, if any.
    pub timeout: Option<Duration>,
    /// Proxy selection.
    pub proxy: HttpProxySetting,
}

impl HttpClientBuilder {
    /// The connection settings configured so far.
    #[must_use]
    pub fn settings(&self) -> HttpClientSettings {
        HttpClientSettings {
            connect_timeout: self.connect_timeout,
            read_timeout: self.read_timeout,
            timeout: self.timeout,
            // Pinned destinations always connect directly, whatever proxy was selected.
            proxy: match (&self.proxy, self.pinned.is_empty()) {
                (ProxyPolicy::System, true) => HttpProxySetting::System,
                (ProxyPolicy::Explicit(_), true) => HttpProxySetting::Explicit,
                (_, _) => HttpProxySetting::Disabled,
            },
        }
    }

    /// Set the pool-wide default identity; malformed values fail before network I/O.
    /// For shared multi-session clients, override User-Agent on each request instead.
    pub fn user_agent(mut self, value: impl Into<String>) -> Self {
        self.user_agent = value.into();
        self
    }
    /// Bound connection establishment independently from response or transfer deadlines.
    pub fn connect_timeout(mut self, value: Duration) -> Self {
        self.connect_timeout = value;
        self
    }
    /// Bound each idle read, including waiting for response headers during streamed uploads.
    pub fn read_timeout(mut self, value: Duration) -> Self {
        self.read_timeout = Some(value);
        self
    }
    /// Set the default whole-exchange deadline through response-body consumption.
    /// Each request can override this using `HttpRequestBuilder::timeout`.
    pub fn timeout(mut self, value: Duration) -> Self {
        self.timeout = Some(value);
        self
    }
    /// Stream owners must supply their own cancellation/progress boundary when disabling a timer.
    pub fn without_total_timeout(mut self) -> Self {
        self.timeout = None;
        self
    }
    /// Disable idle-read timing only when the protocol owns progress and acknowledgement limits.
    pub fn without_read_timeout(mut self) -> Self {
        self.read_timeout = None;
        self
    }
    /// Set how long an idle reusable connection remains in this pool.
    pub fn pool_idle_timeout(mut self, value: Duration) -> Self {
        self.idle_timeout = value;
        self
    }
    /// Bound idle connections retained per host; this is not an active-request concurrency limit.
    pub fn pool_max_idle_per_host(mut self, value: usize) -> Self {
        self.idle_per_host = value;
        self
    }
    /// Disable automatic environment proxies and any previously selected explicit proxy.
    pub fn no_proxy(mut self) -> Self {
        self.proxy = ProxyPolicy::Disabled;
        self
    }
    /// Explicit proxy ignores environment proxy variables.
    pub fn proxy(mut self, value: reqwest::Proxy) -> Self {
        self.proxy = ProxyPolicy::Explicit(Box::new(value));
        self
    }
    /// Extend server trust roots while retaining certificate and hostname verification.
    #[cfg(any(
        feature = "rustls-aws-lc-rs",
        feature = "rustls-ring",
        feature = "native-tls"
    ))]
    pub fn add_root_certificate(mut self, value: reqwest::Certificate) -> Self {
        self.roots.push(value);
        self
    }
    /// A proxy would bypass local DNS pinning, so pinned destinations always use direct connections.
    pub fn resolve_to_addrs(mut self, host: &str, addrs: &[SocketAddr]) -> Self {
        self.pinned.push((host.to_owned(), addrs.to_vec()));
        self.proxy = ProxyPolicy::Disabled;
        self
    }
    /// Install the product observer for async execution; blocking SDKs own their own observation.
    pub fn observer(mut self, value: Arc<dyn HttpObserver>) -> Self {
        self.observer = Some(value);
        self
    }

    /// Create a new, independent connection pool. Clone the returned handle to share it.
    /// Construction configures transport resources but sends no HTTP request.
    /// # Errors
    /// [`HttpClientBuildError::Transport`] for a reqwest configuration error, before any request
    /// is sent.
    pub fn build(self) -> Result<HttpClient, HttpClientBuildError> {
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .user_agent(self.user_agent)
            .connect_timeout(self.connect_timeout)
            .pool_idle_timeout(self.idle_timeout)
            .pool_max_idle_per_host(self.idle_per_host);
        if let Some(value) = self.read_timeout {
            builder = builder.read_timeout(value);
        }
        if let Some(value) = self.timeout {
            builder = builder.timeout(value);
        }
        builder = match self.proxy {
            ProxyPolicy::System => builder,
            ProxyPolicy::Disabled => builder.no_proxy(),
            ProxyPolicy::Explicit(proxy) => builder.no_proxy().proxy(*proxy),
        };
        if !self.pinned.is_empty() {
            builder = builder.no_proxy();
        }
        // The crate's one compiled backend, named explicitly, so reqwest's own default never
        // applies (a dependency unifying another reqwest TLS feature cannot switch it).
        #[cfg(feature = "rustls-ring")]
        derive_rustls_default();
        #[cfg(any(feature = "rustls-aws-lc-rs", feature = "rustls-ring"))]
        {
            builder = builder.tls_backend_rustls();
        }
        #[cfg(feature = "native-tls")]
        {
            builder = builder.tls_backend_native();
        }
        #[cfg(any(
            feature = "rustls-aws-lc-rs",
            feature = "rustls-ring",
            feature = "native-tls"
        ))]
        for certificate in self.roots {
            builder = builder.add_root_certificate(certificate);
        }
        for (host, addrs) in self.pinned {
            builder = builder.resolve_to_addrs(&host, &addrs);
        }
        let client = builder.build().map_err(HttpClientBuildError::Transport)?;
        Ok(match self.observer {
            Some(observer) => HttpClient::observed(client, observer),
            None => client.into(),
        })
    }

    /// Blocking transport for synchronous SDK exporters. Construct/drop outside an async runtime.
    /// It shares UA/redirect/proxy/TLS/pool policy. The blocking SDK owns observation and body I/O;
    /// async observers and idle-read timers are not installed on this boundary.
    /// # Errors
    /// As [`Self::build`].
    #[cfg(feature = "blocking")]
    pub fn build_blocking(self) -> Result<reqwest::blocking::Client, HttpClientBuildError> {
        let mut builder = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .user_agent(self.user_agent)
            .connect_timeout(self.connect_timeout)
            .pool_idle_timeout(self.idle_timeout)
            .pool_max_idle_per_host(self.idle_per_host);
        if let Some(value) = self.timeout {
            builder = builder.timeout(value);
        }
        builder = match self.proxy {
            ProxyPolicy::System => builder,
            ProxyPolicy::Disabled => builder.no_proxy(),
            ProxyPolicy::Explicit(proxy) => builder.no_proxy().proxy(*proxy),
        };
        if !self.pinned.is_empty() {
            builder = builder.no_proxy();
        }
        // The crate's one compiled backend, named explicitly, so reqwest's own default never
        // applies (a dependency unifying another reqwest TLS feature cannot switch it).
        #[cfg(feature = "rustls-ring")]
        derive_rustls_default();
        #[cfg(any(feature = "rustls-aws-lc-rs", feature = "rustls-ring"))]
        {
            builder = builder.tls_backend_rustls();
        }
        #[cfg(feature = "native-tls")]
        {
            builder = builder.tls_backend_native();
        }
        #[cfg(any(
            feature = "rustls-aws-lc-rs",
            feature = "rustls-ring",
            feature = "native-tls"
        ))]
        for certificate in self.roots {
            builder = builder.add_root_certificate(certificate);
        }
        for (host, addrs) in self.pinned {
            builder = builder.resolve_to_addrs(&host, &addrs);
        }
        builder.build().map_err(HttpClientBuildError::Transport)
    }
}

/// Lets rustls derive its process default provider from its features, before reqwest needs it.
///
/// reqwest's provider-less rustls (`rustls-no-provider`, our `rustls-ring`) reads only an
/// *installed* default (reqwest-0.13.5 `src/async_impl/client.rs:721`,
/// `CryptoProvider::get_default`) and panics without one (`:2499`); it never derives one from
/// rustls's features. `rustls::ClientConfig::builder()` runs rustls's own feature-derived
/// initialization, the path redis-rs takes: with ring the only provider compiled into rustls, this
/// chooses nothing, and a provider the application installed first stays. Under
/// `rustls-aws-lc-rs` reqwest uses aws-lc-rs without a default.
///
/// FIXME(TLS): bypasses reqwest's missing ring feature (`rustls-no-provider` reads only an
/// installed default, reqwest-0.13.5 `src/async_impl/client.rs:721`, panics at `:2499`) by
/// triggering rustls's feature-derived default; remove when reqwest offers a ring provider feature
/// or derives the default itself (tracked in #249).
#[cfg(feature = "rustls-ring")]
fn derive_rustls_default() {
    drop(rustls::ClientConfig::builder());
}

#[cfg(test)]
mod tests {
    use super::{HttpClientBuilder, HttpProxySetting};
    use crate::HttpClient;

    /// The crate's one compiled backend (or none) builds a client without any choice.
    #[test]
    fn the_compiled_backend_builds_without_a_choice() {
        HttpClient::builder().build().unwrap();
        #[cfg(feature = "blocking")]
        drop(HttpClient::builder().build_blocking().unwrap());
    }

    #[test]
    fn settings_report_proxy_selection_including_pinning() {
        let builder: HttpClientBuilder = HttpClient::builder();
        assert_eq!(builder.settings().proxy, HttpProxySetting::System);
        assert_eq!(
            builder.clone().no_proxy().settings().proxy,
            HttpProxySetting::Disabled
        );
        let explicit = builder.proxy(reqwest::Proxy::all("http://127.0.0.1:3128").unwrap());
        assert_eq!(explicit.settings().proxy, HttpProxySetting::Explicit);
        let pinned = explicit.resolve_to_addrs("example.test", &[([127, 0, 0, 1], 443).into()]);
        assert_eq!(pinned.settings().proxy, HttpProxySetting::Disabled);
    }
}
