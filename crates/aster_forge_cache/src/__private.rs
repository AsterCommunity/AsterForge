//! Macro expansion support for the test-support `cache_backend_forward!`. Not an API: nothing
//! outside this crate names this module, and its contents change without notice.

/// The clock type [`CacheBackend::gcra_acquire`](crate::CacheBackend::gcra_acquire) takes, aliased
/// here so [`cache_backend_forward!`](crate::cache_backend_forward) expands in a caller without
/// an `aster_forge_utils` dependency.
pub type TimeSource<'a> = dyn aster_forge_utils::time::TimeSource + 'a;
