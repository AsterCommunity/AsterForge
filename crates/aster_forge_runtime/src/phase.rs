//! Error type shared by runtime startup and shutdown phases.

/// Error returned by a runtime startup or shutdown phase.
///
/// Every `E: std::error::Error + Send + Sync + 'static` converts into it, so a phase closure
/// returns product and Forge errors with `?` and keeps their `source()` chain. The runtime adds
/// the phase name: reports keep the error next to the phase name, and
/// [`crate::AsterRuntimeError`] names the failed phase in a typed field.
///
/// Reports store the error as `Arc<dyn Error + Send + Sync>` so they stay `Clone`; callers reach
/// the original type with `downcast_ref` on the report's error.
pub type PhaseError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Error recorded for a phase that panicked.
///
/// The panic payload is not copied into reports or logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("runtime phase panicked")]
pub struct PhasePanicked;
