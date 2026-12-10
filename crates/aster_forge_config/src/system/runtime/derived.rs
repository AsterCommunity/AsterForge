//! [`DerivedConfig`]: a value computed from a runtime configuration and kept until it changes.

use std::sync::{Arc, Mutex, PoisonError, RwLock};

use super::{ConfigReadError, Loaded, SyncConfigSnapshot, SyncRuntimeConfig};

/// A value built from one [`SyncRuntimeConfig`] by one function, and built again only after that
/// configuration changed: an authentication policy or a parsed CORS policy that request handlers
/// read on every request.
///
/// The function reads typed settings with [`ConfigKey::read`](crate::system::ConfigKey::read) and returns a
/// [`ConfigReadError`] for a stored value that does not parse. A derived value is created only
/// from the rows a starting instance loaded ([`Loaded`], from
/// [`SyncRuntimeConfig::load_at_startup`]), so such a value refuses startup ([`Self::new`]);
/// while running, the last good value stays in use ([`Self::get`]).
///
/// ```
/// use aster_forge_config::system::{
///     ConfigReadError, DerivedConfig, SyncConfigSnapshot, SyncRuntimeConfig, SystemConfigEntry,
/// };
/// use aster_forge_utils::setting::Switch;
/// use std::sync::Arc;
///
/// aster_forge_config::define_config_registry! {
///     static REGISTRY: ConfigRegistry<Product> = [SETTINGS];
/// }
/// aster_forge_config::define_config_group! {
///     const SETTINGS: ConfigGroup<Product>;
///     const SIGNUP_OPEN: Switch = ("signup_open", || Switch::from(false));
/// }
/// type Values = SyncConfigSnapshot<Product>;
///
/// struct RuntimeConfig {
///     values: Arc<SyncRuntimeConfig<Product>>,
///     signup_open: DerivedConfig<bool>,
/// }
///
/// impl RuntimeConfig {
///     /// The first load of a starting instance: a stored value that does not parse refuses to
///     /// start, naming its key. Later loads `replace` the rows of `values`.
///     fn load_at_startup(rows: Vec<SystemConfigEntry>) -> Result<Self, ConfigReadError> {
///         let loaded = SyncRuntimeConfig::load_at_startup(rows);
///         Ok(Self {
///             signup_open: DerivedConfig::new(&loaded, signup_open)?,
///             values: loaded.into_config(),
///         })
///     }
/// }
///
/// fn signup_open(values: &Values) -> Result<bool, ConfigReadError> {
///     Ok(SIGNUP_OPEN.read(values)?.get())
/// }
/// # fn main() {
/// # let config = RuntimeConfig::load_at_startup(Vec::new()).unwrap();
/// # assert!(!*config.signup_open.get());
/// # }
/// ```
///
/// # Freshness
///
/// [`Self::get`] compares revisions with the configuration itself and listens to no notification.
/// Once a [`replace`](SyncRuntimeConfig::replace), [`apply`](SyncRuntimeConfig::apply) or
/// [`remove`](SyncRuntimeConfig::remove) that changed a value has returned, every later `get`
/// returns a value built from the new configuration, or the last good value if the new one is
/// refused. Only a change those calls report counts: a row whose bookkeeping alone moved
/// (`updated_at`, `updated_by`) and a change held until a restart do not.
///
/// # One build per change
///
/// Readers that meet a change together wait for one build instead of each running their own, so
/// a refusal is logged once per change. They cannot use the old value meanwhile: a revoked setting
/// must not outlive the change. No lock of the configuration is held while the function runs, so
/// a long build never delays a reader or a writer of other values.
///
/// # A refused value while running
///
/// When a build is refused, the last good value stays in use, kept under the new configuration
/// so the function does not run again until the next change. A refused stored value warns once,
/// naming its key (never the value), with the error chain at DEBUG; another change that leaves the
/// same value refused does not warn again, and a different refused value does. Another change
/// while the refused value keeps the last good value in use (a change the build may read, or not)
/// is logged at INFO, naming the refused key. The first build that succeeds again logs once at INFO. A build stops at its first refused
/// value, so a second one is reported after the first is fixed. Each `DerivedConfig` reports for
/// itself: a key two of them read warns in each.
pub struct DerivedConfig<D> {
    /// The cache and the build function, typed by the cache's registry `R`.
    source: Box<dyn Source<D>>,
    /// Held only to copy the value out or to store a new one.
    built: RwLock<Built<D>>,
    /// Held while `build` runs.
    building: Mutex<()>,
}

struct Built<D> {
    revision: u64,
    value: Arc<D>,
    /// The stored value the last build refused, while the value is the last good one.
    refused: Option<Refused>,
}

/// A refused stored value: its key and the stored text, compared to tell a new refused value
/// from the same one. Kept in memory only, like the configuration it came from; never logged.
#[derive(PartialEq, Eq)]
struct Refused {
    key: &'static str,
    stored: Option<String>,
}

/// The cache a [`DerivedConfig`] reads and its build function, both typed by the registry marker
/// `R` of the cache (#613). A trait object, crate-internal, so that `DerivedConfig<D>` has no
/// registry parameter: products name derived values far more often than their cache (one
/// alias), and the build function's type names `R`, so neither a function pointer nor a
/// `&'static` registry can stand in for it. One allocation per derived value, at startup; a box,
/// as nothing else holds it.
trait Source<D>: Send + Sync {
    /// The cache's revision.
    fn revision(&self) -> u64;

    /// A build from the current snapshot.
    fn build(&self) -> Build<D>;
}

/// One build: the revision of the snapshot it read, its result, and for a refusal the stored text
/// of the refused key.
struct Build<D> {
    revision: u64,
    result: Result<D, ConfigReadError>,
    refused_stored: Option<String>,
}

/// The [`Source`] of a cache of the registry `R`.
struct Typed<R, D> {
    config: Arc<SyncRuntimeConfig<R>>,
    build: fn(&SyncConfigSnapshot<R>) -> Result<D, ConfigReadError>,
}

impl<R, D> Source<D> for Typed<R, D> {
    fn revision(&self) -> u64 {
        self.config.revision()
    }

    fn build(&self) -> Build<D> {
        let (revision, snapshot) = self.config.versioned_snapshot();
        let result = (self.build)(&snapshot);
        let refused_stored = result
            .as_ref()
            .err()
            .and_then(|error| snapshot.get(error.key()).map(str::to_owned));
        Build {
            revision,
            result,
            refused_stored,
        }
    }
}

impl<D: 'static> DerivedConfig<D> {
    /// Derives a value with `build` from the cache `loaded` holds, built now from the rows a
    /// starting instance loaded.
    ///
    /// `build` is a function pointer: it captures nothing, so the value depends only on the
    /// snapshot it is given. It must not reach `get` of the value it builds through a static,
    /// directly or through another `DerivedConfig` whose function calls back: it would wait for
    /// itself, and two values that get each other deadlock two readers. A shared intermediate
    /// value is a function both call with the snapshot.
    ///
    /// A panic in `build` unwinds into the call that ran it. Nothing is stored, and the next
    /// `get` runs `build` again. Refuse an invalid value with a [`ConfigReadError`] instead.
    ///
    /// `build` never logs a stored value: read settings with
    /// [`ConfigKey::read`](crate::system::ConfigKey::read), whose error names the key.
    ///
    /// # Errors
    ///
    /// Returns the [`ConfigReadError`] of the first loaded value that does not parse: the
    /// startup refusal. Nothing is logged.
    pub fn new<R: 'static>(
        loaded: &Loaded<R>,
        build: fn(&SyncConfigSnapshot<R>) -> Result<D, ConfigReadError>,
    ) -> Result<Self, ConfigReadError> {
        let source = Typed {
            config: loaded.config().clone(),
            build,
        };
        let Build {
            revision, result, ..
        } = source.build();
        let value = Arc::new(result?);
        Ok(Self {
            source: Box::new(source),
            built: RwLock::new(Built {
                revision,
                value,
                refused: None,
            }),
            building: Mutex::new(()),
        })
    }

    /// The value for the current configuration, or the last good value while a stored value is
    /// refused.
    pub fn get(&self) -> Arc<D> {
        if let Some(value) = self.current() {
            return value;
        }
        let _building = self.building.lock().unwrap_or_else(PoisonError::into_inner);
        // Another reader may have built it while this one waited.
        if let Some(value) = self.current() {
            return value;
        }
        // The value is stored under the revision of the snapshot it is built from. A change
        // during the build leaves that revision behind, so the next `get` builds again.
        let Build {
            revision,
            result,
            refused_stored,
        } = self.source.build();
        let mut built = self.built.write().unwrap_or_else(PoisonError::into_inner);
        built.revision = revision;
        let report = match result {
            Ok(value) => {
                built.value = Arc::new(value);
                built
                    .refused
                    .take()
                    .map(|refused| Report::Accepted(refused.key))
            }
            Err(error) => {
                let refused = Refused {
                    key: error.key(),
                    stored: refused_stored,
                };
                let new = built.refused.as_ref() != Some(&refused);
                built.refused = Some(refused);
                Some(Report::Refused { error, new })
            }
        };
        let value = built.value.clone();
        drop(built);
        if let Some(report) = report {
            report.log();
        }
        value
    }

    /// The kept value, if it was built (or kept) for the current configuration.
    fn current(&self) -> Option<Arc<D>> {
        let revision = self.source.revision();
        let built = self.built.read().unwrap_or_else(PoisonError::into_inner);
        (built.revision == revision).then(|| built.value.clone())
    }
}

/// What a build has to tell the operator, logged after the lock is released.
enum Report {
    /// A stored value is refused; `new` when it was not the refused value before.
    Refused { error: ConfigReadError, new: bool },
    /// The value builds again after a refusal of `key`.
    Accepted(&'static str),
}

impl Report {
    fn log(self) {
        match self {
            Self::Refused { error, new } => {
                let key = error.key();
                if new {
                    aster_forge_logging::warn!(
                        key,
                        "invalid runtime config; the last good value stays in use, and the next \
                         start is refused until it is fixed"
                    );
                } else {
                    // Another change (the build may not even read it) while the refused value
                    // keeps the last good value in use.
                    aster_forge_logging::info!(
                        key,
                        "runtime config changed while a refused value keeps the last good one in use"
                    );
                }
                // The parse error is the setting type's, which may be a product's: escaped, and
                // at DEBUG (#307 R6).
                aster_forge_logging::debug!(
                    key,
                    error = ?aster_forge_logging::EscapedChain::new(&error),
                    "runtime config refused"
                );
            }
            Self::Accepted(key) => {
                aster_forge_logging::info!(key, "runtime config accepted again");
            }
        }
    }
}

impl<D> std::fmt::Debug for DerivedConfig<D> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The value may hold secrets.
        formatter
            .debug_struct("DerivedConfig")
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests;
