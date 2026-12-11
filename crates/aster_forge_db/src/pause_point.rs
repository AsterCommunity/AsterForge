//! The [`pause_point!`](crate::pause_point) macro.
//!
//! Both definitions live here, outside the feature-gated `testing::interleave` module,
//! because production code must compile against the macro in every build. The
//! `test-support` feature (or the crate's own `cfg(test)`) selects the live one;
//! otherwise the macro expands to a block whose only content is an unnamed
//! `const` checking that the name is a string, so the point leaves no code, no
//! symbol and no dependency in the build.

/// Declares a named pause point for deterministic interleaving tests.
///
/// Place it in async production code at the step a race test needs to stop,
/// typically between a read and the write that depends on it:
///
/// ```ignore
/// let group = policy_repo::find_group(db, user_id).await?;
/// aster_forge_db::pause_point!("policy_snapshot.after_read");
/// snapshot.set(user_id, group);
/// ```
///
/// Without the `test-support` feature it expands to a block holding only a
/// compile-time check that the name is a `&'static str`: release builds
/// contain no code for it. With the feature, the point pauses only a task that
/// a `testing::interleave::Scenario` spawned and only while that scenario has the
/// point armed; anywhere else it returns immediately. Use it only inside
/// async functions or blocks, because the live expansion awaits. The name must
/// be a string literal, in every build:
///
/// ```compile_fail,E0308
/// async fn misnamed() {
///     aster_forge_db::pause_point!(42);
/// }
/// ```
#[cfg(any(test, feature = "test-support"))]
#[macro_export]
macro_rules! pause_point {
    ($point:literal $(,)?) => {
        $crate::testing::interleave::pause($point).await
    };
}

/// Declares a named pause point for deterministic interleaving tests.
///
/// Place it in async production code at the step a race test needs to stop,
/// typically between a read and the write that depends on it:
///
/// ```ignore
/// let group = policy_repo::find_group(db, user_id).await?;
/// aster_forge_db::pause_point!("policy_snapshot.after_read");
/// snapshot.set(user_id, group);
/// ```
///
/// Without the `test-support` feature it expands to a block holding only a
/// compile-time check that the name is a `&'static str`: release builds
/// contain no code for it. With the feature, the point pauses only a task that
/// a `testing::interleave::Scenario` spawned and only while that scenario has the
/// point armed; anywhere else it returns immediately. Use it only inside
/// async functions or blocks, because the live expansion awaits. The name must
/// be a string literal, in every build:
///
/// ```compile_fail,E0308
/// async fn misnamed() {
///     aster_forge_db::pause_point!(42);
/// }
/// ```
#[cfg(not(any(test, feature = "test-support")))]
#[macro_export]
macro_rules! pause_point {
    ($point:literal $(,)?) => {{
        // Compile-time only: keeps `pause_point!(42)` an error in every build.
        const _: &str = $point;
    }};
}
