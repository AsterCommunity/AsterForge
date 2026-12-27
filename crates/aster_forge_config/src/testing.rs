//! Test helpers (feature `test-support-notification` or `test-support`, `[dev-dependencies]` only):
//! setting round-trip checks and the [`ScriptedConfigNotifier`] reload-notification double.

use std::fmt::Debug;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;

use crate::system::{
    ConfigChangeNotifier, ConfigKey, ConfigNotification, ConfigReloadMessage, SettingValue,
    validate_storage_value,
};
use crate::{ConfigNotificationError, Result};

/// A [`ConfigChangeNotifier`] for tests whose publish answers are scripted and whose published
/// messages are recorded (#987).
///
/// Clones share one state, so a test keeps a clone to inspect and hands another to the code
/// under test. Every publish attempt is counted; while failures are scripted it returns
/// [`ConfigNotificationError::ChannelClosed`] without recording the message, and once they are
/// spent it records the message and returns `Ok(())`. `subscribe` always fails with
/// [`ConfigNotificationError::ChannelClosed`]: use [`InMemoryConfigNotifier`] when a test also
/// needs a working subscription.
///
/// [`InMemoryConfigNotifier`]: crate::system::InMemoryConfigNotifier
///
/// ```
/// use aster_forge_config::system::ConfigChangeNotifier as _;
/// use aster_forge_config::testing::ScriptedConfigNotifier;
///
/// # async fn check() {
/// let notifier = ScriptedConfigNotifier::default();
/// notifier.fail_all_publishes();
/// # let message = aster_forge_config::system::ConfigReloadMessage::new(
/// #     aster_forge_utils::reverse_dns::ReverseDns::new("com.example.test"),
/// #     aster_forge_utils::id::RuntimeId::generate(),
/// #     ["site.title"],
/// # );
/// assert!(notifier.publish_reload(message).await.is_err());
/// assert_eq!(notifier.publish_attempts(), 1);
/// assert!(notifier.published().is_empty());
/// # }
/// ```
#[derive(Clone, Debug, Default)]
pub struct ScriptedConfigNotifier {
    state: Arc<ScriptedConfigNotifierState>,
}

#[derive(Debug, Default)]
struct ScriptedConfigNotifierState {
    published: Mutex<Vec<ConfigReloadMessage>>,
    publish_attempts: AtomicUsize,
    publish_failures: AtomicUsize,
}

impl ScriptedConfigNotifier {
    /// Fails the next `count` publish attempts with
    /// [`ConfigNotificationError::ChannelClosed`], then accepts publishes again.
    pub fn fail_next_publishes(&self, count: usize) {
        self.state.publish_failures.store(count, Ordering::SeqCst);
    }

    /// Fails every publish attempt with [`ConfigNotificationError::ChannelClosed`].
    pub fn fail_all_publishes(&self) {
        self.state
            .publish_failures
            .store(usize::MAX, Ordering::SeqCst);
    }

    /// How many publish calls were attempted, failed and accepted ones alike.
    #[must_use]
    pub fn publish_attempts(&self) -> usize {
        self.state.publish_attempts.load(Ordering::SeqCst)
    }

    /// Every message accepted by `publish_reload` so far, in order.
    #[must_use]
    pub fn published(&self) -> Vec<ConfigReloadMessage> {
        self.lock_published().clone()
    }

    /// Takes one scripted publish failure, if any remain.
    fn take_publish_failure(&self) -> bool {
        let mut remaining = self.state.publish_failures.load(Ordering::SeqCst);
        loop {
            let Some(next) = remaining.checked_sub(1) else {
                return false;
            };
            match self.state.publish_failures.compare_exchange(
                remaining,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return true,
                Err(current) => remaining = current,
            }
        }
    }

    fn lock_published(&self) -> std::sync::MutexGuard<'_, Vec<ConfigReloadMessage>> {
        // Nothing panics while the lock is held, so a poisoned list is still consistent.
        self.state
            .published
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl ConfigChangeNotifier for ScriptedConfigNotifier {
    async fn publish_reload(&self, message: ConfigReloadMessage) -> Result<()> {
        self.state.publish_attempts.fetch_add(1, Ordering::SeqCst);
        if self.take_publish_failure() {
            return Err(ConfigNotificationError::ChannelClosed.into());
        }
        self.lock_published().push(message);
        Ok(())
    }

    async fn subscribe(&self) -> Result<ConfigNotification> {
        Err(ConfigNotificationError::ChannelClosed.into())
    }
}

/// Asserts that a setting type stores what it reads (#512): each of `samples` parses, its
/// `Display` (the stored form) fits `T::VALUE_TYPE` (a boolean is `true` or `false`, a string
/// array is a JSON array of strings, ...) and parses back to an equal value that prints the same
/// text, and `key`'s default does the same. A stored form that does not fit its value type would
/// make every save fail the registry's output check. Call it once per setting type, with the inputs the type
/// normalizes (surrounding whitespace, other spellings) among the samples, for example
/// `assert_setting_round_trips(&TRASH_RETENTION_DAYS, &["7", " 30 ", "0030"])`.
///
/// # Panics
///
/// Panics, naming the key and the sample's position, when a sample does not parse or does not
/// read back as it was stored. The message quotes the samples and stored forms: they are test
/// data.
pub fn assert_setting_round_trips<T, R>(key: &ConfigKey<T, R>, samples: &[&str])
where
    T: SettingValue + PartialEq + Debug,
{
    let name = key.key();
    for (index, sample) in samples.iter().enumerate() {
        let what = format!("sample {index} ({sample:?})");
        if let Some(parsed) = parse_or_fail::<T>(name, &what, sample) {
            assert_stores_what_it_reads(name, &what, &parsed);
        }
    }
    assert_stores_what_it_reads(name, "the default", &key.default_value());
}

/// `text` parsed as `T`; a failed assertion when it does not parse.
fn parse_or_fail<T: SettingValue>(name: &str, what: &str, text: &str) -> Option<T> {
    let parsed = text.parse::<T>().map_err(|error| error.to_string());
    assert!(
        parsed.is_ok(),
        "{name}: {what} does not parse: {}",
        parsed.as_ref().err().map_or("", String::as_str)
    );
    parsed.ok()
}

fn assert_stores_what_it_reads<T>(name: &str, what: &str, value: &T)
where
    T: SettingValue + PartialEq + Debug,
{
    let stored = value.to_string();
    let what = format!("{what}, stored as {stored:?},");
    let fits = validate_storage_value(T::VALUE_TYPE, &stored).map_err(|error| error.to_string());
    assert!(
        fits.is_ok(),
        "{name}: {what} does not fit {}: {}",
        T::VALUE_TYPE.as_str(),
        fits.as_ref().err().map_or("", String::as_str)
    );
    if let Some(read) = parse_or_fail::<T>(name, &what, &stored) {
        assert_eq!(&read, value, "{name}: {what} reads back as another value");
        assert_eq!(
            read.to_string(),
            stored,
            "{name}: {what} is stored differently once read"
        );
    }
}

#[cfg(test)]
mod tests;
