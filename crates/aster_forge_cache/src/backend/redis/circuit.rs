//! The fallback circuit: when operations skip Redis, and which success may close it.

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Why a Redis operation gave no answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RedisFailure {
    /// The circuit is open, the connection failed or timed out, or the server is in a transient
    /// state: what the fallback circuit and a caller's fallback policy exist for.
    Unavailable,
    /// A deterministic command or data error (WRONGTYPE, NOPERM, a script error): retrying
    /// elsewhere would not fix it.
    Command,
}

/// The fallback circuit. While `Open`, operations skip Redis; once the cooldown expires the
/// circuit is `Probing`: operations reach Redis again, but it only counts as closed when one
/// succeeds. Each outage therefore reports one opening and one closing, whether it ends on the
/// first probe or after several.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum CircuitState {
    #[default]
    Closed,
    Open {
        until: Instant,
    },
    Probing,
}

/// Which opening of the circuit an operation was admitted under. Every opening starts a new
/// epoch, so the answer to a request sent before it cannot close it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CircuitEpoch(u64);

#[derive(Default)]
pub(super) struct RedisAvailability {
    state: Mutex<(CircuitState, u64)>,
}

impl RedisAvailability {
    /// How long operations still skip Redis; `None` once they may reach it.
    #[cfg(test)]
    pub(super) fn unavailable_for(&self, now: Instant) -> Option<Duration> {
        self.admit(now).err()
    }

    /// Admits an operation to Redis, returning the epoch it runs in, or how long the circuit
    /// stays open.
    pub(super) fn admit(&self, now: Instant) -> std::result::Result<CircuitEpoch, Duration> {
        let mut guard = self.lock_state();
        let (state, epoch) = &mut *guard;
        match *state {
            CircuitState::Open { until } if until > now => Err(until.duration_since(now)),
            CircuitState::Open { .. } => {
                *state = CircuitState::Probing;
                Ok(CircuitEpoch(*epoch))
            }
            CircuitState::Closed | CircuitState::Probing => Ok(CircuitEpoch(*epoch)),
        }
    }

    /// Opens (or reopens) the circuit for `cooldown` and starts a new epoch; `true` only when it
    /// was closed, so an outage reports one opening however many operations fail.
    pub(super) fn mark_failure(&self, now: Instant, cooldown: Duration) -> bool {
        let mut guard = self.lock_state();
        let (state, epoch) = &mut *guard;
        let was_closed = *state == CircuitState::Closed;
        *state = CircuitState::Open {
            until: now.checked_add(cooldown).unwrap_or(now),
        };
        *epoch = epoch.wrapping_add(1);
        was_closed
    }

    /// Closes the circuit after a success admitted in `admitted`; `true` only when that closed
    /// an open or probing circuit, so recovery reports once. A success admitted before the
    /// latest opening is stale (its request may have left before the outage) and changes
    /// nothing: its caller still gets the answer, but the circuit keeps its cooldown.
    pub(super) fn mark_success(&self, admitted: CircuitEpoch) -> bool {
        let mut guard = self.lock_state();
        let (state, epoch) = &mut *guard;
        if admitted.0 != *epoch {
            return false;
        }
        std::mem::take(state) != CircuitState::Closed
    }

    /// The current epoch, for tests that close the circuit by hand.
    #[cfg(test)]
    pub(super) fn epoch(&self) -> CircuitEpoch {
        CircuitEpoch(self.lock_state().1)
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, (CircuitState, u64)> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}
