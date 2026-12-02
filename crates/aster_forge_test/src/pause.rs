//! Named pause points for deterministic interleaving tests of the template builders.
//!
//! Outside this crate's own tests every point compiles to an immediately ready future. Inside
//! them, a test arms a point by name, waits until a task reaches it, and releases it, so races
//! (a second builder waiting on the server lock, a builder dying before it publishes) are
//! reproduced in a fixed order instead of with sleeps.

#[cfg(not(test))]
pub(crate) fn point(_name: &str) -> std::future::Ready<()> {
    std::future::ready(())
}

#[cfg(test)]
pub(crate) use armed::Pause;
#[cfg(test)]
#[cfg(test)]
pub(crate) use armed::point;

#[cfg(test)]
mod armed {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use tokio::sync::Notify;

    #[derive(Default)]
    struct Slot {
        reached: Notify,
        release: Notify,
    }

    static POINTS: Mutex<Option<HashMap<String, Arc<Slot>>>> = Mutex::new(None);

    fn slot(name: &str) -> Option<Arc<Slot>> {
        POINTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(|points| points.get(name).cloned())
    }

    pub(crate) async fn point(name: &str) {
        if let Some(slot) = slot(name) {
            slot.reached.notify_one();
            slot.release.notified().await;
        }
    }

    /// An armed pause point. Names must be unique per test (they embed a template name).
    pub(crate) struct Pause {
        name: String,
        slot: Arc<Slot>,
    }

    impl Pause {
        pub(crate) fn arm(name: impl Into<String>) -> Self {
            let name = name.into();
            let slot = Arc::new(Slot::default());
            POINTS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_or_insert_with(HashMap::new)
                .insert(name.clone(), Arc::clone(&slot));
            Self { name, slot }
        }

        /// Waits until a task reaches the point. Panics after a minute, so a task that failed
        /// before reaching it (its panic is in its join handle) cannot hang the test.
        pub(crate) async fn reached(&self) {
            tokio::time::timeout(
                std::time::Duration::from_mins(1),
                self.slot.reached.notified(),
            )
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "no task reached pause point {} within a minute; check the paused task's \
                         join handle for its error",
                    self.name
                )
            });
        }

        /// Lets the paused task continue and disarms the point.
        pub(crate) fn release(self) {
            self.slot.release.notify_one();
        }
    }

    impl Drop for Pause {
        fn drop(&mut self) {
            if let Some(points) = POINTS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_mut()
            {
                points.remove(&self.name);
            }
        }
    }
}
