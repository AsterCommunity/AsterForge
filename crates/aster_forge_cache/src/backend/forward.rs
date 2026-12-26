//! Test support: [`cache_backend_forward!`](crate::cache_backend_forward), the forwarding
//! bodies a [`CacheBackend`](crate::CacheBackend) test double writes.
//!
//! Compiled only with the `test-support` feature (or the crate's own unit tests); without the
//! feature the macro does not exist, so production code cannot use it. Production wrappers write
//! the forwarding methods by hand: `CacheBackend` deliberately has no default implementations
//! (except `delete_many` and `delete_one_in_group`), so a wrapper must forward every method and
//! cannot silently skip one. The macro keeps that rule while sparing a test double the
//! boilerplate: the double still writes its own `impl CacheBackend for …` and names each method
//! it overrides; the others come from the macro. It emits the `#[async_trait::async_trait]`-
//! desugared signatures, so it is placed inside an `#[async_trait::async_trait]` `impl` block:
//! the caller's own `async fn` overrides are transformed as usual, and the macro's methods are
//! already in the desugared form the trait declares.

/// Forwards the [`CacheBackend`](crate::CacheBackend) methods to `self.$field`.
///
/// Test support: available only with the `test-support` feature, which products enable in
/// `[dev-dependencies]`. A production wrapper cannot use it and writes its forwarding methods
/// by hand, because `CacheBackend` deliberately has no default implementations.
///
/// Put it inside a `#[async_trait::async_trait]` `impl CacheBackend for …` block: with no
/// `except`, every method forwards to `self.$field`; with `except`, the listed methods are left
/// to the caller, which writes them as usual. A test double that counts one call writes only
/// that method and still cannot forget the rest:
///
/// ```
/// use std::sync::Arc;
/// use aster_forge_cache::{CacheBackend, CacheMetrics, cache_backend_forward};
/// use aster_forge_cache::MemoryCache;
///
/// struct Counting {
///     inner: Arc<dyn CacheBackend>,
/// }
///
/// #[async_trait::async_trait]
/// impl CacheBackend for Counting {
///     cache_backend_forward!(inner; except get_bytes);
///
///     async fn get_bytes(&self, key: &str) -> Option<Vec<u8>> {
///         // Count the read, then forward it.
///         self.inner.get_bytes(key).await
///     }
/// }
/// # let _cache = Counting { inner: Arc::new(MemoryCache::new(60, CacheMetrics::disabled())) };
/// ```
///
/// The field may be the inner backend itself or an `Arc<dyn CacheBackend>`; the macro only calls
/// the trait's methods through it. The emitted set is fixed: adding a method to
/// [`CacheBackend`](crate::CacheBackend) updates this macro in the same change, so every test
/// double that uses it keeps compiling and forwarding that method.
#[macro_export]
macro_rules! cache_backend_forward {
    ($field:tt) => {
        $crate::cache_backend_forward!($field; except);
    };
    ($field:tt; except $($skip:ident),* $(,)?) => {
        $crate::cache_backend_forward!(@each $field; $($skip),*;
            backend_name, scope, health_check, get_bytes, take_bytes, set_bytes,
            set_bytes_if_absent, increment, check_gcra_support, gcra_acquire, delete, delete_many,
            lookup_in_group, fill_in_group, delete_in_group, delete_one_in_group,
            invalidate_group);
    };
    // Recurses over the method list, one `(@one …)` per method.
    (@each $field:tt; $($skip:ident),*; $($method:ident),+ $(,)?) => {
        $crate::cache_backend_forward!(@next $field; [$($skip),*]; $($method),+);
    };
    (@next $field:tt; [$($skip:ident),*]; $method:ident $(, $rest:ident)*) => {
        $crate::cache_backend_forward!(@one $field $method; $($skip),*);
        $crate::cache_backend_forward!(@next $field; [$($skip),*]; $($rest),*);
    };
    (@next $field:tt; [$($skip:ident),*];) => {};

    // Emit the method's body unless its name is in the skip list, matched literally.
    (@one $f:tt backend_name; backend_name $(, $r:ident)*) => {};
    (@one $f:tt backend_name; $h:ident $(, $r:ident)*) => { $crate::cache_backend_forward!(@one $f backend_name; $($r),*); };
    (@one $f:tt backend_name;) => { $crate::cache_backend_forward!(@emit $f backend_name); };
    (@one $f:tt scope; scope $(, $r:ident)*) => {};
    (@one $f:tt scope; $h:ident $(, $r:ident)*) => { $crate::cache_backend_forward!(@one $f scope; $($r),*); };
    (@one $f:tt scope;) => { $crate::cache_backend_forward!(@emit $f scope); };
    (@one $f:tt health_check; health_check $(, $r:ident)*) => {};
    (@one $f:tt health_check; $h:ident $(, $r:ident)*) => { $crate::cache_backend_forward!(@one $f health_check; $($r),*); };
    (@one $f:tt health_check;) => { $crate::cache_backend_forward!(@emit $f health_check); };
    (@one $f:tt get_bytes; get_bytes $(, $r:ident)*) => {};
    (@one $f:tt get_bytes; $h:ident $(, $r:ident)*) => { $crate::cache_backend_forward!(@one $f get_bytes; $($r),*); };
    (@one $f:tt get_bytes;) => { $crate::cache_backend_forward!(@emit $f get_bytes); };
    (@one $f:tt take_bytes; take_bytes $(, $r:ident)*) => {};
    (@one $f:tt take_bytes; $h:ident $(, $r:ident)*) => { $crate::cache_backend_forward!(@one $f take_bytes; $($r),*); };
    (@one $f:tt take_bytes;) => { $crate::cache_backend_forward!(@emit $f take_bytes); };
    (@one $f:tt set_bytes; set_bytes $(, $r:ident)*) => {};
    (@one $f:tt set_bytes; $h:ident $(, $r:ident)*) => { $crate::cache_backend_forward!(@one $f set_bytes; $($r),*); };
    (@one $f:tt set_bytes;) => { $crate::cache_backend_forward!(@emit $f set_bytes); };
    (@one $f:tt set_bytes_if_absent; set_bytes_if_absent $(, $r:ident)*) => {};
    (@one $f:tt set_bytes_if_absent; $h:ident $(, $r:ident)*) => { $crate::cache_backend_forward!(@one $f set_bytes_if_absent; $($r),*); };
    (@one $f:tt set_bytes_if_absent;) => { $crate::cache_backend_forward!(@emit $f set_bytes_if_absent); };
    (@one $f:tt increment; increment $(, $r:ident)*) => {};
    (@one $f:tt increment; $h:ident $(, $r:ident)*) => { $crate::cache_backend_forward!(@one $f increment; $($r),*); };
    (@one $f:tt increment;) => { $crate::cache_backend_forward!(@emit $f increment); };
    (@one $f:tt check_gcra_support; check_gcra_support $(, $r:ident)*) => {};
    (@one $f:tt check_gcra_support; $h:ident $(, $r:ident)*) => { $crate::cache_backend_forward!(@one $f check_gcra_support; $($r),*); };
    (@one $f:tt check_gcra_support;) => { $crate::cache_backend_forward!(@emit $f check_gcra_support); };
    (@one $f:tt gcra_acquire; gcra_acquire $(, $r:ident)*) => {};
    (@one $f:tt gcra_acquire; $h:ident $(, $r:ident)*) => { $crate::cache_backend_forward!(@one $f gcra_acquire; $($r),*); };
    (@one $f:tt gcra_acquire;) => { $crate::cache_backend_forward!(@emit $f gcra_acquire); };
    (@one $f:tt delete; delete $(, $r:ident)*) => {};
    (@one $f:tt delete; $h:ident $(, $r:ident)*) => { $crate::cache_backend_forward!(@one $f delete; $($r),*); };
    (@one $f:tt delete;) => { $crate::cache_backend_forward!(@emit $f delete); };
    (@one $f:tt delete_many; delete_many $(, $r:ident)*) => {};
    (@one $f:tt delete_many; $h:ident $(, $r:ident)*) => { $crate::cache_backend_forward!(@one $f delete_many; $($r),*); };
    (@one $f:tt delete_many;) => { $crate::cache_backend_forward!(@emit $f delete_many); };
    (@one $f:tt lookup_in_group; lookup_in_group $(, $r:ident)*) => {};
    (@one $f:tt lookup_in_group; $h:ident $(, $r:ident)*) => { $crate::cache_backend_forward!(@one $f lookup_in_group; $($r),*); };
    (@one $f:tt lookup_in_group;) => { $crate::cache_backend_forward!(@emit $f lookup_in_group); };
    (@one $f:tt fill_in_group; fill_in_group $(, $r:ident)*) => {};
    (@one $f:tt fill_in_group; $h:ident $(, $r:ident)*) => { $crate::cache_backend_forward!(@one $f fill_in_group; $($r),*); };
    (@one $f:tt fill_in_group;) => { $crate::cache_backend_forward!(@emit $f fill_in_group); };
    (@one $f:tt delete_in_group; delete_in_group $(, $r:ident)*) => {};
    (@one $f:tt delete_in_group; $h:ident $(, $r:ident)*) => { $crate::cache_backend_forward!(@one $f delete_in_group; $($r),*); };
    (@one $f:tt delete_in_group;) => { $crate::cache_backend_forward!(@emit $f delete_in_group); };
    (@one $f:tt delete_one_in_group; delete_one_in_group $(, $r:ident)*) => {};
    (@one $f:tt delete_one_in_group; $h:ident $(, $r:ident)*) => { $crate::cache_backend_forward!(@one $f delete_one_in_group; $($r),*); };
    (@one $f:tt delete_one_in_group;) => { $crate::cache_backend_forward!(@emit $f delete_one_in_group); };
    (@one $f:tt invalidate_group; invalidate_group $(, $r:ident)*) => {};
    (@one $f:tt invalidate_group; $h:ident $(, $r:ident)*) => { $crate::cache_backend_forward!(@one $f invalidate_group; $($r),*); };
    (@one $f:tt invalidate_group;) => { $crate::cache_backend_forward!(@emit $f invalidate_group); };

    // The forwarding bodies, desugared the way `#[async_trait::async_trait]` declares them.
    (@emit $field:tt backend_name) => {
        fn backend_name(&self) -> &'static str { self.$field.backend_name() }
    };
    (@emit $field:tt scope) => {
        fn scope(&self) -> $crate::CacheScope { self.$field.scope() }
    };
    (@emit $field:tt health_check) => {
        fn health_check<'life0, 'async_trait>(&'life0 self)
            -> ::std::pin::Pin<::std::boxed::Box<dyn ::std::future::Future<Output = $crate::Result<()>> + ::std::marker::Send + 'async_trait>>
        where 'life0: 'async_trait, Self: 'async_trait {
            ::std::boxed::Box::pin(async move { self.$field.health_check().await })
        }
    };
    (@emit $field:tt get_bytes) => {
        fn get_bytes<'life0, 'life1, 'async_trait>(&'life0 self, key: &'life1 str)
            -> ::std::pin::Pin<::std::boxed::Box<dyn ::std::future::Future<Output = Option<Vec<u8>>> + ::std::marker::Send + 'async_trait>>
        where 'life0: 'async_trait, 'life1: 'async_trait, Self: 'async_trait {
            ::std::boxed::Box::pin(async move { self.$field.get_bytes(key).await })
        }
    };
    (@emit $field:tt take_bytes) => {
        fn take_bytes<'life0, 'life1, 'async_trait>(&'life0 self, key: &'life1 str)
            -> ::std::pin::Pin<::std::boxed::Box<dyn ::std::future::Future<Output = Option<Vec<u8>>> + ::std::marker::Send + 'async_trait>>
        where 'life0: 'async_trait, 'life1: 'async_trait, Self: 'async_trait {
            ::std::boxed::Box::pin(async move { self.$field.take_bytes(key).await })
        }
    };
    (@emit $field:tt set_bytes) => {
        fn set_bytes<'life0, 'life1, 'async_trait>(&'life0 self, key: &'life1 str, value: Vec<u8>, ttl_secs: Option<u64>)
            -> ::std::pin::Pin<::std::boxed::Box<dyn ::std::future::Future<Output = ()> + ::std::marker::Send + 'async_trait>>
        where 'life0: 'async_trait, 'life1: 'async_trait, Self: 'async_trait {
            ::std::boxed::Box::pin(async move { self.$field.set_bytes(key, value, ttl_secs).await })
        }
    };
    (@emit $field:tt set_bytes_if_absent) => {
        fn set_bytes_if_absent<'life0, 'life1, 'async_trait>(&'life0 self, key: &'life1 str, value: Vec<u8>, ttl_secs: Option<u64>)
            -> ::std::pin::Pin<::std::boxed::Box<dyn ::std::future::Future<Output = $crate::SetIfAbsent> + ::std::marker::Send + 'async_trait>>
        where 'life0: 'async_trait, 'life1: 'async_trait, Self: 'async_trait {
            ::std::boxed::Box::pin(async move { self.$field.set_bytes_if_absent(key, value, ttl_secs).await })
        }
    };
    (@emit $field:tt increment) => {
        fn increment<'life0, 'life1, 'async_trait>(&'life0 self, key: &'life1 str, delta: u64, ttl_secs: Option<u64>)
            -> ::std::pin::Pin<::std::boxed::Box<dyn ::std::future::Future<Output = Option<u64>> + ::std::marker::Send + 'async_trait>>
        where 'life0: 'async_trait, 'life1: 'async_trait, Self: 'async_trait {
            ::std::boxed::Box::pin(async move { self.$field.increment(key, delta, ttl_secs).await })
        }
    };
    (@emit $field:tt check_gcra_support) => {
        fn check_gcra_support<'life0, 'async_trait>(&'life0 self, eviction: $crate::RedisEvictionPolicy)
            -> ::std::pin::Pin<::std::boxed::Box<dyn ::std::future::Future<Output = ::std::result::Result<(), $crate::GcraStartupError>> + ::std::marker::Send + 'async_trait>>
        where 'life0: 'async_trait, Self: 'async_trait {
            ::std::boxed::Box::pin(async move { self.$field.check_gcra_support(eviction).await })
        }
    };
    (@emit $field:tt gcra_acquire) => {
        fn gcra_acquire<'life0, 'life1, 'life2, 'life3, 'async_trait>(
            &'life0 self,
            ready: &'life1 $crate::GcraReady,
            key: &'life2 str,
            limit: $crate::GcraLimit,
            clock: &'life3 $crate::__private::TimeSource<'life3>,
            fallback: $crate::GcraFallback,
        ) -> ::std::pin::Pin<::std::boxed::Box<dyn ::std::future::Future<Output = ::std::result::Result<$crate::GcraOutcome, $crate::GcraError>> + ::std::marker::Send + 'async_trait>>
        where 'life0: 'async_trait, 'life1: 'async_trait, 'life2: 'async_trait, 'life3: 'async_trait, Self: 'async_trait {
            ::std::boxed::Box::pin(async move { self.$field.gcra_acquire(ready, key, limit, clock, fallback).await })
        }
    };
    (@emit $field:tt delete) => {
        fn delete<'life0, 'life1, 'async_trait>(&'life0 self, key: &'life1 str)
            -> ::std::pin::Pin<::std::boxed::Box<dyn ::std::future::Future<Output = ()> + ::std::marker::Send + 'async_trait>>
        where 'life0: 'async_trait, 'life1: 'async_trait, Self: 'async_trait {
            ::std::boxed::Box::pin(async move { self.$field.delete(key).await })
        }
    };
    (@emit $field:tt delete_many) => {
        fn delete_many<'life0, 'life1, 'async_trait>(&'life0 self, keys: &'life1 [String])
            -> ::std::pin::Pin<::std::boxed::Box<dyn ::std::future::Future<Output = ()> + ::std::marker::Send + 'async_trait>>
        where 'life0: 'async_trait, 'life1: 'async_trait, Self: 'async_trait {
            ::std::boxed::Box::pin(async move { self.$field.delete_many(keys).await })
        }
    };
    (@emit $field:tt lookup_in_group) => {
        fn lookup_in_group<'life0, 'life1, 'life2, 'async_trait>(&'life0 self, group: &'life1 $crate::CacheGroup, leaf: &'life2 str)
            -> ::std::pin::Pin<::std::boxed::Box<dyn ::std::future::Future<Output = $crate::GroupLookup> + ::std::marker::Send + 'async_trait>>
        where 'life0: 'async_trait, 'life1: 'async_trait, 'life2: 'async_trait, Self: 'async_trait {
            ::std::boxed::Box::pin(async move { self.$field.lookup_in_group(group, leaf).await })
        }
    };
    (@emit $field:tt fill_in_group) => {
        fn fill_in_group<'life0, 'async_trait>(&'life0 self, fill: $crate::GroupFill, value: Vec<u8>, ttl_secs: Option<u64>)
            -> ::std::pin::Pin<::std::boxed::Box<dyn ::std::future::Future<Output = $crate::FillOutcome> + ::std::marker::Send + 'async_trait>>
        where 'life0: 'async_trait, Self: 'async_trait {
            ::std::boxed::Box::pin(async move { self.$field.fill_in_group(fill, value, ttl_secs).await })
        }
    };
    (@emit $field:tt delete_in_group) => {
        fn delete_in_group<'life0, 'life1, 'life2, 'life3, 'async_trait>(&'life0 self, group: &'life1 $crate::CacheGroup, leaves: &'life2 [&'life3 str])
            -> ::std::pin::Pin<::std::boxed::Box<dyn ::std::future::Future<Output = ()> + ::std::marker::Send + 'async_trait>>
        where 'life0: 'async_trait, 'life1: 'async_trait, 'life2: 'async_trait, 'life3: 'async_trait, Self: 'async_trait {
            ::std::boxed::Box::pin(async move { self.$field.delete_in_group(group, leaves).await })
        }
    };
    (@emit $field:tt delete_one_in_group) => {
        fn delete_one_in_group<'life0, 'life1, 'life2, 'async_trait>(&'life0 self, group: &'life1 $crate::CacheGroup, leaf: &'life2 str)
            -> ::std::pin::Pin<::std::boxed::Box<dyn ::std::future::Future<Output = ()> + ::std::marker::Send + 'async_trait>>
        where 'life0: 'async_trait, 'life1: 'async_trait, 'life2: 'async_trait, Self: 'async_trait {
            ::std::boxed::Box::pin(async move { self.$field.delete_one_in_group(group, leaf).await })
        }
    };
    (@emit $field:tt invalidate_group) => {
        fn invalidate_group<'life0, 'life1, 'async_trait>(&'life0 self, group: &'life1 $crate::CacheGroup)
            -> ::std::pin::Pin<::std::boxed::Box<dyn ::std::future::Future<Output = ()> + ::std::marker::Send + 'async_trait>>
        where 'life0: 'async_trait, 'life1: 'async_trait, Self: 'async_trait {
            ::std::boxed::Box::pin(async move { self.$field.invalidate_group(group).await })
        }
    };
}
