//! Build script: refuse to compile `aster_forge_db`'s test hooks into a release-profile build,
//! and publish the compiled database backends for `aster_forge_db_migration` (`links` metadata,
//! see `publish_backends`, #293).
//!
//! The `test-support` feature (also implied by `database-container-tests`) makes `pause_point!`
//! live and exposes the `testing::interleave` scenario API and commit-failure injection. Those
//! hooks belong in test binaries only. A product that enables the feature through its normal
//! `[dependencies]` instead of `[dev-dependencies]` gets them compiled into its shipping binary
//! through Cargo feature unification, so a release-profile build with the feature fails here.
//!
//! # What is detected
//!
//! The guard reads Cargo's `PROFILE` build-script variable. Cargo sets it to `release` for the
//! `release` profile, the built-in `bench` profile, and every custom profile that (transitively)
//! `inherits = "release"`, and to `debug` for `dev`, `test` and every profile that inherits from
//! `dev`. Products ship from `release` or a custom profile derived from it (for example the
//! service template's `profiling` and `release-performance`), so all of those are guarded.
//!
//! Optimization level and debug assertions are deliberately not used: products raise `opt-level`
//! in `dev` for faster test runs, and release-derived profiles may turn debug assertions back on,
//! so neither separates shipping from non-shipping builds. A product that ships from a
//! `dev`-derived profile is outside this guard; aster-automation's test-only feature guard
//! (dependency-graph check in CI) still covers it.
//!
//! # Escape hatch
//!
//! Release-profile *test* runs that legitimately need the feature (`cargo test --release`,
//! `cargo bench`) set `ASTER_FORGE_ALLOW_TEST_SUPPORT_IN_RELEASE=1`. Any other value is rejected
//! so a typo cannot silently disable the guard. The variable is test-only: never set it for a
//! build that produces a shipping artifact.

use std::env;

const FEATURE_ENV: &str = "CARGO_FEATURE_TEST_SUPPORT";
const ESCAPE_HATCH_ENV: &str = "ASTER_FORGE_ALLOW_TEST_SUPPORT_IN_RELEASE";

fn main() {
    // Any explicit `rerun-if` directive replaces Cargo's default "rerun when any package file
    // changes", so name the script itself too. `PROFILE` and `CARGO_FEATURE_*` need no directive:
    // a different profile or feature set is already a separate build-script fingerprint.
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-env-changed={ESCAPE_HATCH_ENV}");

    publish_backends();

    let test_support = env::var_os(FEATURE_ENV).is_some();
    let release_profile = env::var("PROFILE").is_ok_and(|profile| profile == "release");
    if !(test_support && release_profile) {
        return;
    }

    let escape_hatch = env::var(ESCAPE_HATCH_ENV).ok();
    if escape_hatch.as_deref() == Some("1") {
        println!(
            "cargo::warning=the test-only `test-support` feature is enabled in a release-profile build \
             because {ESCAPE_HATCH_ENV}=1; the result contains test hooks and must not ship"
        );
        return;
    }

    for line in violation_message(escape_hatch.as_deref()) {
        println!("cargo::error={line}");
    }
}

/// The database backends this build compiles, as `links` metadata (#293): Cargo hands it to the
/// build script of every crate that depends on this one directly, as `DEP_ASTER_FORGE_DB_BACKENDS`
/// (a comma-separated list, empty without a backend). `aster_forge_db_migration`'s build script
/// refuses a build where it lacks one of them.
fn publish_backends() {
    let backends: Vec<&str> = ["sqlite", "postgres", "mysql"]
        .into_iter()
        .filter(|backend| {
            env::var_os(format!("CARGO_FEATURE_{}", backend.to_uppercase())).is_some()
        })
        .collect();
    println!("cargo::metadata=backends={}", backends.join(","));
}

/// One line per `cargo::error` directive: Cargo fails the build after the script exits and prints
/// every line, also for registry and git dependencies whose warnings it hides.
fn violation_message(escape_hatch: Option<&str>) -> Vec<String> {
    let mut lines = vec![
        "the test-only `test-support` feature of `aster_forge_db` is enabled in a release-profile \
         build"
            .to_owned(),
        "`test-support` (also implied by `database-container-tests`) compiles live pause points, \
         the `testing::interleave` scenario API and commit-failure injection into the binary"
            .to_owned(),
        "enable it only through `[dev-dependencies]`, never through `[dependencies]` of a crate \
         that ships"
            .to_owned(),
        "find the dependency edge that enables it with: cargo tree -e features -i aster_forge_db"
            .to_owned(),
        format!(
            "release-profile test runs (`cargo test --release`, `cargo bench`) that need the \
             feature may set {ESCAPE_HATCH_ENV}=1; never set it for a build that ships"
        ),
    ];
    if let Some(value) = escape_hatch {
        lines.push(format!(
            "{ESCAPE_HATCH_ENV} is set to `{value}`, which is not `1`, so it is ignored"
        ));
    }
    lines
}
