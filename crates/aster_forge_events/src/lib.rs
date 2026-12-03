//! Product-neutral transient event transport primitives.
//!
//! This crate owns broker connection lifecycle, reconnect backoff, shutdown cancellation, and
//! raw payload delivery. Products own payload schemas, authorization, origin filtering, and the
//! local event semantics built on top of the transport.

// redis-rs silently prefers rustls when both TLS integrations are compiled in, so "both" would
// leave the backend to whichever dependency edge enabled the second one (#166).
#[cfg(all(feature = "redis", feature = "redis-native-tls"))]
compile_error!(
    "aster_forge_events: features `redis` (rustls) and `redis-native-tls` select the Redis TLS backend and \
     are mutually exclusive; enable exactly one, and find the edge that enabled the other with \
     `cargo tree -e features -i aster_forge_events`"
);

mod supervisor;
mod transient_bus;

#[cfg(any(feature = "redis", feature = "redis-native-tls"))]
mod redis_transport;

pub use supervisor::{
    EventConnectionObservation, EventConnectionState, EventReconnectPolicy,
    EventSubscriptionSource, EventSubscriptionUpdate, supervise_event_subscription,
};
pub use transient_bus::TransientEventBus;

#[cfg(any(feature = "redis", feature = "redis-native-tls"))]
pub use redis_transport::{
    EventConnectionObserver, RedisEventBus, RedisEventBusError, RedisEventReconnectPolicy,
    RedisEventSubscription,
};
