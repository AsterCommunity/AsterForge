//! [`DerivedConfig`]: a value computed from a runtime configuration and kept until it changes.

use std::sync::{Arc, Mutex, PoisonError, RwLock};

use super::{RuntimeConfigRecord, SyncConfigSnapshot, SyncRuntimeConfig};
use crate::SystemConfigEntry;

type Build<D, T> = dyn Fn(&SyncConfigSnapshot<T>) -> D + Send + Sync;

/// A value built from one [`SyncRuntimeConfig`] by one function, and built again only after that
/// configuration changed: a parsed CORS policy or an authentication policy that request handlers
/// read on every request.
///
/// ```
/// use std::sync::Arc;
/// use aster_forge_config::{DerivedConfig, SyncConfigSnapshot, SyncRuntimeConfig, read_bool};
///
/// struct RuntimeConfig {
///     values: Arc<SyncRuntimeConfig>,
///     signup_open: DerivedConfig<bool>,
/// }
///
/// impl RuntimeConfig {
///     fn new() -> Self {
///         let values = Arc::new(SyncRuntimeConfig::new());
///         Self {
///             signup_open: DerivedConfig::new(values.clone(), |values: &SyncConfigSnapshot| {
///                 read_bool(values, "signup_open", false)
///             }),
///             values,
///         }
///     }
/// }
/// # let config = RuntimeConfig::new();
/// # assert!(!*config.signup_open.get());
/// # assert_eq!(config.values.get("signup_open"), None);
/// ```
///
/// # Freshness
///
/// [`Self::get`] compares revisions with the configuration itself and listens to no notification.
/// Once a [`replace`](SyncRuntimeConfig::replace), [`apply`](SyncRuntimeConfig::apply) or
/// [`remove`](SyncRuntimeConfig::remove) that changed a value has returned, every later `get`
/// returns a value built from the new configuration. Only a change those calls report counts: a
/// row whose bookkeeping alone moved ([`RuntimeConfigRecord::same_config_as`]) and a change held
/// until a restart do not.
///
/// # One build per change
///
/// Readers that meet a change together wait for one build instead of each running their own, so
/// what the function logs about an invalid value appears once per change. They cannot use the old
/// value meanwhile: a revoked setting must not outlive the change. No lock of the configuration
/// is held while the function runs, so a long build never delays a reader or a writer of other
/// values.
///
/// One invalid value may go unlogged: when it replaces another invalid value of the same key while
/// the function still reads the old one, the old value's refusal counts for both, and the key is
/// logged once.
pub struct DerivedConfig<D, T = SystemConfigEntry> {
    config: Arc<SyncRuntimeConfig<T>>,
    build: Box<Build<D, T>>,
    /// Held only to copy the value out or to store a new one.
    built: RwLock<Option<Built<D>>>,
    /// Held while `build` runs.
    building: Mutex<()>,
}

struct Built<D> {
    revision: u64,
    value: Arc<D>,
}

impl<D, T> DerivedConfig<D, T>
where
    T: RuntimeConfigRecord,
{
    /// Derives a value from `config` with `build`. Nothing is built before the first
    /// [`Self::get`].
    ///
    /// `build` reads only the snapshot it is given. It must not reach `get` of the value it
    /// builds, directly or through another `DerivedConfig` whose function calls back: it would
    /// wait for itself, and two values that get each other deadlock two readers. A shared
    /// intermediate value is a function both call with the snapshot.
    ///
    /// A panic in `build` unwinds into the `get` that ran it. Nothing is stored, and every later
    /// or waiting `get` runs `build` again, so each one panics until the configuration or the
    /// cause changes: fall back to a default for an invalid value instead.
    ///
    /// `build` never logs a stored value: use the `read_*` helpers, or log the key behind
    /// [`ConfigValueLookup::first_refusal`](crate::ConfigValueLookup::first_refusal), which is
    /// `true` once until the value changes or the configuration is loaded again.
    pub fn new(
        config: Arc<SyncRuntimeConfig<T>>,
        build: impl Fn(&SyncConfigSnapshot<T>) -> D + Send + Sync + 'static,
    ) -> Self {
        Self {
            config,
            build: Box::new(build),
            built: RwLock::new(None),
            building: Mutex::new(()),
        }
    }

    /// The value for the current configuration.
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
        let (revision, snapshot) = self.config.versioned_snapshot();
        let value = Arc::new((self.build)(&snapshot));
        *self.built.write().unwrap_or_else(PoisonError::into_inner) = Some(Built {
            revision,
            value: value.clone(),
        });
        value
    }

    /// The kept value, if it was built from the current configuration.
    fn current(&self) -> Option<Arc<D>> {
        let revision = self.config.revision();
        self.built
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .filter(|built| built.revision == revision)
            .map(|built| built.value.clone())
    }
}

impl<D, T> std::fmt::Debug for DerivedConfig<D, T> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The value may hold secrets.
        formatter
            .debug_struct("DerivedConfig")
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests;
