//! Runtime assembly for the product service.

pub mod assembly;
pub mod entrypoint;
pub mod metrics;
pub mod state;

pub use state::{AppState, LoggingHealth};
