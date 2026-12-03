//! The only reqwest pool construction point. No arbitrary redirect/TLS bypass hooks.
use crate::{HttpClient, HttpObserver};
use aster_forge_utils::tls::{TlsBackend, TlsBackendChoiceError, resolve_tls_backend};
use std::{net::SocketAddr, sync::Arc, time::Duration};

/// The TLS backends this build compiled in. Rustls is the baseline (AWS-LC fallback or the
/// provider selected at application startup); native TLS is used only when the product chooses
/// it, by enabling only `native-tls` or by passing [`TlsBackend::Native`].
///
/// With exactly one backend compiled in, a builder without a choice uses that one. With both
/// compiled in (Cargo feature unification can do that), [`HttpClientBuilder::build`] requires
/// [`HttpClientBuilder::tls_backend`] and otherwise fails with
/// [`HttpClientBuildError::TlsBackendNotChosen`]: Forge never falls back to native TLS. A choice
/// this build did not compile fails with [`HttpClientBuildError::TlsBackendNotCompiled`].
const COMPILED_TLS_BACKENDS: &[TlsBackend] = &[
    #[cfg(feature = "rustls")]
    TlsBackend::Rustls,
    #[cfg(feature = "native-tls")]
    TlsBackend::Native,
];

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
    #[cfg(any(feature = "rustls", feature = "native-tls"))]
    roots: Vec<reqwest::Certificate>,
    tls_backend: Option<TlsBackend>,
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
            #[cfg(any(feature = "rustls", feature = "native-tls"))]
            roots: Vec::new(),
            tls_backend: None,
            pinned: Vec::new(),
            observer: None,
        }
    }
}
/// Why [`HttpClientBuilder::build`] or [`HttpClientBuilder::build_blocking`] made no client.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum HttpClientBuildError {
    /// Both the rustls and the native-tls backends are compiled in, and the builder was given no
    /// [`TlsBackend`]. Forge does not pick one: native TLS is never an implicit default.
    #[error(
        "both TLS backends are compiled in (rustls and native-tls) and none was chosen; call \
         HttpClientBuilder::tls_backend(TlsBackend::Rustls) or \
         HttpClientBuilder::tls_backend(TlsBackend::Native)"
    )]
    TlsBackendNotChosen,
    /// The builder chose a [`TlsBackend`] that `aster_forge_http` was built without.
    #[error(
        "the {backend} TLS backend was chosen but aster_forge_http was built without its \
         `{backend}` feature"
    )]
    TlsBackendNotCompiled {
        /// The chosen backend.
        backend: TlsBackend,
    },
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
    /// The explicitly chosen TLS backend; `None` when the builder resolves it at build time.
    pub tls_backend: Option<TlsBackend>,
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
            tls_backend: self.tls_backend,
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

    /// The backend the client will use: the explicit choice, or the only compiled backend;
    /// `None` without any TLS backend.
    ///
    /// # Errors
    /// [`HttpClientBuildError::TlsBackendNotChosen`] when both backends are compiled in and none
    /// was chosen, [`HttpClientBuildError::TlsBackendNotCompiled`] when the choice is not
    /// compiled in.
    pub fn resolved_tls_backend(&self) -> Result<Option<TlsBackend>, HttpClientBuildError> {
        resolve_tls_backend(self.tls_backend, COMPILED_TLS_BACKENDS).map_err(|error| match error {
            TlsBackendChoiceError::NotChosen => HttpClientBuildError::TlsBackendNotChosen,
            TlsBackendChoiceError::NotCompiled { backend } => {
                HttpClientBuildError::TlsBackendNotCompiled { backend }
            }
        })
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
    /// Select a compiled TLS backend without changing certificate or hostname verification.
    /// Required when both backends are compiled in; with one, it is that one already. A backend
    /// this build did not compile fails [`Self::build`].
    pub fn tls_backend(mut self, backend: TlsBackend) -> Self {
        self.tls_backend = Some(backend);
        self
    }
    /// Extend server trust roots while retaining certificate and hostname verification.
    #[cfg(any(feature = "rustls", feature = "native-tls"))]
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
    /// [`HttpClientBuildError::TlsBackendNotChosen`] when both TLS backends are compiled in and
    /// none was chosen, or [`HttpClientBuildError::Transport`] for a reqwest configuration error;
    /// both before any request is sent.
    pub fn build(self) -> Result<HttpClient, HttpClientBuildError> {
        let backend = self.resolved_tls_backend()?;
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
        // Always explicit, so reqwest's own default (native TLS when both are compiled) never applies.
        // `resolved_tls_backend` returns only a compiled backend; the refusals below keep that
        // typed instead of a panic.
        if let Some(backend) = backend {
            #[cfg(not(any(feature = "rustls", feature = "native-tls")))]
            return Err(HttpClientBuildError::TlsBackendNotCompiled { backend });
            #[cfg(any(feature = "rustls", feature = "native-tls"))]
            {
                builder = match backend {
                    #[cfg(feature = "rustls")]
                    TlsBackend::Rustls => builder.tls_backend_rustls(),
                    #[cfg(feature = "native-tls")]
                    TlsBackend::Native => builder.tls_backend_native(),
                    #[cfg(not(all(feature = "rustls", feature = "native-tls")))]
                    backend => {
                        return Err(HttpClientBuildError::TlsBackendNotCompiled { backend });
                    }
                };
            }
        }
        #[cfg(any(feature = "rustls", feature = "native-tls"))]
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
        let backend = self.resolved_tls_backend()?;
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
        // Always explicit, so reqwest's own default (native TLS when both are compiled) never applies.
        // `resolved_tls_backend` returns only a compiled backend; the refusals below keep that
        // typed instead of a panic.
        if let Some(backend) = backend {
            #[cfg(not(any(feature = "rustls", feature = "native-tls")))]
            return Err(HttpClientBuildError::TlsBackendNotCompiled { backend });
            #[cfg(any(feature = "rustls", feature = "native-tls"))]
            {
                builder = match backend {
                    #[cfg(feature = "rustls")]
                    TlsBackend::Rustls => builder.tls_backend_rustls(),
                    #[cfg(feature = "native-tls")]
                    TlsBackend::Native => builder.tls_backend_native(),
                    #[cfg(not(all(feature = "rustls", feature = "native-tls")))]
                    backend => {
                        return Err(HttpClientBuildError::TlsBackendNotCompiled { backend });
                    }
                };
            }
        }
        #[cfg(any(feature = "rustls", feature = "native-tls"))]
        for certificate in self.roots {
            builder = builder.add_root_certificate(certificate);
        }
        for (host, addrs) in self.pinned {
            builder = builder.resolve_to_addrs(&host, &addrs);
        }
        builder.build().map_err(HttpClientBuildError::Transport)
    }
}

#[cfg(test)]
mod tests {
    use super::{HttpClientBuilder, HttpProxySetting, TlsBackend};
    use crate::HttpClient;

    #[cfg(all(feature = "rustls", feature = "native-tls"))]
    #[test]
    fn both_backends_without_a_choice_is_a_typed_error_naming_the_call() {
        use super::HttpClientBuildError;
        let builder = HttpClient::builder();
        assert!(matches!(
            builder.resolved_tls_backend(),
            Err(HttpClientBuildError::TlsBackendNotChosen)
        ));
        let error = builder.build().err().unwrap();
        assert!(matches!(error, HttpClientBuildError::TlsBackendNotChosen));
        let message = error.to_string();
        for needle in [
            "rustls",
            "native-tls",
            "tls_backend(TlsBackend::Rustls)",
            "tls_backend(TlsBackend::Native)",
        ] {
            assert!(message.contains(needle), "{message}");
        }
        #[cfg(feature = "blocking")]
        assert!(matches!(
            HttpClient::builder().build_blocking().err().unwrap(),
            HttpClientBuildError::TlsBackendNotChosen
        ));
    }

    #[cfg(any(feature = "rustls", feature = "native-tls"))]
    #[test]
    fn an_explicit_choice_is_the_resolved_backend_and_builds() {
        crate::test_support::initialize_tls();
        for backend in [
            #[cfg(feature = "rustls")]
            TlsBackend::Rustls,
            #[cfg(feature = "native-tls")]
            TlsBackend::Native,
        ] {
            let builder = HttpClient::builder().tls_backend(backend);
            assert_eq!(builder.settings().tls_backend, Some(backend));
            assert_eq!(builder.resolved_tls_backend().unwrap(), Some(backend));
            builder.build().unwrap();
        }
    }

    #[cfg(not(all(feature = "rustls", feature = "native-tls")))]
    #[test]
    fn a_single_or_no_backend_resolves_without_a_choice_and_never_to_an_absent_one() {
        crate::test_support::initialize_tls();
        let builder = HttpClient::builder();
        assert_eq!(builder.settings().tls_backend, None);
        #[cfg(feature = "rustls")]
        let expected = Some(TlsBackend::Rustls);
        #[cfg(feature = "native-tls")]
        let expected = Some(TlsBackend::Native);
        #[cfg(not(any(feature = "rustls", feature = "native-tls")))]
        let expected: Option<TlsBackend> = None;
        assert_eq!(builder.resolved_tls_backend().unwrap(), expected);
        builder.build().unwrap();
    }

    /// A choice this build did not compile is refused at build time with the backend, never
    /// replaced by the compiled one.
    #[cfg(not(all(feature = "rustls", feature = "native-tls")))]
    #[test]
    fn a_backend_this_build_lacks_is_a_typed_error_naming_its_feature() {
        use super::{COMPILED_TLS_BACKENDS, HttpClientBuildError};
        let missing: Vec<TlsBackend> = [TlsBackend::Rustls, TlsBackend::Native]
            .into_iter()
            .filter(|backend| !COMPILED_TLS_BACKENDS.contains(backend))
            .collect();
        assert_ne!(missing.len(), 0);
        for backend in missing {
            let builder = HttpClient::builder().tls_backend(backend);
            assert!(matches!(
                builder.resolved_tls_backend(),
                Err(HttpClientBuildError::TlsBackendNotCompiled { backend: refused })
                    if refused == backend
            ));
            let error = builder.clone().build().err().unwrap();
            assert!(matches!(
                error,
                HttpClientBuildError::TlsBackendNotCompiled { backend: refused } if refused == backend
            ));
            assert!(
                error
                    .to_string()
                    .contains(&format!("`{}`", backend.feature())),
                "{error}"
            );
            #[cfg(feature = "blocking")]
            assert!(matches!(
                builder.build_blocking().err().unwrap(),
                HttpClientBuildError::TlsBackendNotCompiled { backend: refused } if refused == backend
            ));
        }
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
