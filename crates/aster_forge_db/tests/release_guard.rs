//! The build-script guard that refuses `test-support` in a release-profile build.
//!
//! Each test drives a real `cargo` against a tiny fixture crate that depends on this crate by path,
//! so the actual `build.rs` runs exactly as it does in a product. The fixture uses `cargo check`:
//! build scripts are compiled and run with the same `PROFILE` and feature variables as under
//! `cargo build`, but the dependency tree skips codegen, which keeps the release and custom-profile
//! cases cheap. One case runs `cargo build --release` to pin that the guard behaves the same there.
//!
//! The fixture and its target directory live under `CARGO_TARGET_TMPDIR`, shared by all cases and
//! across runs, so only the first run pays for checking the dependency tree. The tests are ignored
//! by default because even that first run takes a while; CI runs them in the `aster_forge_db` crate
//! job with `cargo test -p aster_forge_db --test release_guard -- --ignored`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Mutex, MutexGuard, PoisonError};

const ESCAPE_HATCH_ENV: &str = "ASTER_FORGE_ALLOW_TEST_SUPPORT_IN_RELEASE";
const VIOLATION: &str = "the test-only `test-support` feature of `aster_forge_db` is enabled in a \
                         release-profile build";

/// All cases share one fixture and target directory; Cargo's directory lock would serialize them
/// anyway, and the rebuild case needs its sequence of builds to run uninterrupted.
static FIXTURE_LOCK: Mutex<()> = Mutex::new(());

struct Fixture {
    _guard: MutexGuard<'static, ()>,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let guard = FIXTURE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("aster_forge_db_release_guard");
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let workspace_lock = manifest_dir.join("../../Cargo.lock");

        let manifest = format!(
            r#"[package]
name = "release_guard_fixture"
version = "0.0.0"
edition = "2024"
publish = false

# Not part of the Forge workspace even though it sits under its target directory.
[workspace]

[dependencies]
aster_forge_db = {{ path = '{}', default-features = false }}

[features]
test-support = ["aster_forge_db/test-support"]
database-container-tests = ["aster_forge_db/database-container-tests"]

# Shipping profiles in products derive from `release` (the template's `profiling`,
# `release-performance`); the guard must cover them.
[profile.shipping]
inherits = "release"

# Products raise `opt-level` in dev-derived profiles for faster tests; those are not shipping
# profiles and stay unguarded.
[profile.optimized-dev]
inherits = "dev"
opt-level = 3
"#,
            manifest_dir.display()
        );

        write_if_changed(&root.join("Cargo.toml"), manifest.as_bytes());
        write_if_changed(&root.join("src/lib.rs"), b"//! Release-guard fixture.\n");
        // Start from the workspace's resolution so the fixture builds the same dependency versions
        // without touching the network. Copy it only once: Cargo then adds the fixture package and
        // prunes unused entries, and later runs reuse that result. A packaged copy of this crate
        // has no workspace lock; Cargo then resolves the fixture from scratch.
        let fixture_lock = root.join("Cargo.lock");
        if !fixture_lock.exists() && workspace_lock.exists() {
            fs::copy(&workspace_lock, &fixture_lock).expect("copy the workspace Cargo.lock");
        }

        Self {
            _guard: guard,
            root,
        }
    }

    /// Runs `cargo <subcommand> <args>` on the fixture with the escape hatch set to
    /// `escape_hatch`, or removed when `None`, whatever the surrounding environment holds.
    fn cargo(&self, subcommand: &str, args: &[&str], escape_hatch: Option<&str>) -> Outcome {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let mut command = Command::new(cargo);
        command
            .current_dir(&self.root)
            .arg(subcommand)
            .args(args)
            .arg("--target-dir")
            .arg(self.root.join("target"))
            .env("CARGO_TERM_COLOR", "never")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_TARGET_DIR");
        match escape_hatch {
            Some(value) => command.env(ESCAPE_HATCH_ENV, value),
            None => command.env_remove(ESCAPE_HATCH_ENV),
        };
        let Output { status, stderr, .. } = command.output().expect("run cargo on the fixture");
        Outcome {
            description: format!(
                "cargo {subcommand} {args:?} with {ESCAPE_HATCH_ENV}={escape_hatch:?}"
            ),
            success: status.success(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        }
    }

    fn check(&self, args: &[&str], escape_hatch: Option<&str>) -> Outcome {
        self.cargo("check", args, escape_hatch)
    }
}

struct Outcome {
    description: String,
    success: bool,
    stderr: String,
}

impl Outcome {
    fn assert_passes(&self) -> &Self {
        assert!(
            self.success,
            "{} should build, but failed:\n{}",
            self.description, self.stderr
        );
        assert!(
            !self.stderr.contains(VIOLATION),
            "{} reported the guard violation:\n{}",
            self.description,
            self.stderr
        );
        self
    }

    /// Asserts the build failed because of the guard and printed the complete instructions.
    fn assert_refused(&self) -> &Self {
        assert!(
            !self.success,
            "{} should be refused, but built:\n{}",
            self.description, self.stderr
        );
        for expected in [
            VIOLATION,
            "also implied by `database-container-tests`",
            "enable it only through `[dev-dependencies]`",
            "cargo tree -e features -i aster_forge_db",
            "may set ASTER_FORGE_ALLOW_TEST_SUPPORT_IN_RELEASE=1",
        ] {
            self.assert_stderr_contains(expected);
        }
        self
    }

    fn assert_stderr_contains(&self, expected: &str) -> &Self {
        assert!(
            self.stderr.contains(expected),
            "{}: stderr lacks {expected:?}:\n{}",
            self.description,
            self.stderr
        );
        self
    }

    fn assert_stderr_lacks(&self, unexpected: &str) -> &Self {
        assert!(
            !self.stderr.contains(unexpected),
            "{}: stderr unexpectedly contains {unexpected:?}:\n{}",
            self.description,
            self.stderr
        );
        self
    }
}

fn write_if_changed(path: &Path, contents: &[u8]) {
    if fs::read(path).is_ok_and(|current| current == contents) {
        return;
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create fixture directory");
    }
    fs::write(path, contents).expect("write fixture file");
}

#[test]
#[ignore = "builds a fixture crate with cargo; run with --ignored"]
fn release_with_test_support_is_refused() {
    let fixture = Fixture::new();
    fixture
        .check(&["--release", "--features", "test-support"], None)
        .assert_refused()
        .assert_stderr_lacks("which is not `1`");
    // `cargo build` runs the same build script; pin that the guard does not depend on `check`.
    fixture
        .cargo("build", &["--release", "--features", "test-support"], None)
        .assert_refused();
}

#[test]
#[ignore = "builds a fixture crate with cargo; run with --ignored"]
fn release_with_database_container_tests_is_refused() {
    let fixture = Fixture::new();
    fixture
        .check(
            &["--release", "--features", "database-container-tests"],
            None,
        )
        .assert_refused();
}

#[test]
#[ignore = "builds a fixture crate with cargo; run with --ignored"]
fn release_derived_profiles_with_test_support_are_refused() {
    let fixture = Fixture::new();
    for profile in ["shipping", "bench"] {
        fixture
            .check(&["--profile", profile, "--features", "test-support"], None)
            .assert_refused();
    }
}

#[test]
#[ignore = "builds a fixture crate with cargo; run with --ignored"]
fn release_without_test_support_passes() {
    let fixture = Fixture::new();
    fixture.check(&["--release"], None).assert_passes();
}

#[test]
#[ignore = "builds a fixture crate with cargo; run with --ignored"]
fn dev_derived_profiles_with_test_support_pass() {
    let fixture = Fixture::new();
    for args in [
        &["--features", "test-support"][..],
        &["--features", "database-container-tests"],
        &["--profile", "optimized-dev", "--features", "test-support"],
    ] {
        fixture.check(args, None).assert_passes();
    }
}

#[test]
#[ignore = "builds a fixture crate with cargo; run with --ignored"]
fn escape_hatch_allows_release_with_a_warning() {
    let fixture = Fixture::new();
    for feature in ["test-support", "database-container-tests"] {
        fixture
            .check(&["--release", "--features", feature], Some("1"))
            .assert_passes()
            .assert_stderr_contains("the result contains test hooks and must not ship");
    }
}

#[test]
#[ignore = "builds a fixture crate with cargo; run with --ignored"]
fn escape_hatch_rejects_values_other_than_one() {
    let fixture = Fixture::new();
    for value in ["true", "0", ""] {
        fixture
            .check(&["--release", "--features", "test-support"], Some(value))
            .assert_refused()
            .assert_stderr_contains(&format!(
                "{ESCAPE_HATCH_ENV} is set to `{value}`, which is not `1`, so it is ignored"
            ));
    }
}

/// A build that succeeded through the escape hatch must not stay cached once the variable is
/// unset or changed; without `rerun-if-env-changed` Cargo would reuse the passing build script run.
#[test]
#[ignore = "builds a fixture crate with cargo; run with --ignored"]
fn changing_the_escape_hatch_reruns_the_guard() {
    let fixture = Fixture::new();
    let args = &["--release", "--features", "test-support"];

    fixture.check(args, Some("1")).assert_passes();
    fixture.check(args, None).assert_refused();
    fixture.check(args, Some("1")).assert_passes();
    fixture.check(args, Some("0")).assert_refused();
    // Back to the cached passing configuration, then unset again: still refused.
    fixture.check(args, Some("1")).assert_passes();
    fixture.check(args, None).assert_refused();
}
