//! The outputs, one module per cargo feature. Each builds a layer over the filtered registry; a new
//! output (OTLP, journald) is one more module, one more [`OutputConfig`](crate::OutputConfig)
//! variant and one more arm in [`Logging::init`](crate::Logging::init).

use tracing_subscriber::Registry;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::{Layer, Layered};

#[cfg(feature = "fmt")]
pub(crate) mod fmt;
#[cfg(feature = "log")]
pub(crate) mod log;

/// The subscriber every output layer sits on: the registry under the one level filter.
pub(crate) type Filtered = Layered<Targets, Registry>;

/// One output. Outputs differ in type, so the builder holds them boxed, one per configured output.
pub(crate) type BoxedLayer = Box<dyn Layer<Filtered> + Send + Sync>;
