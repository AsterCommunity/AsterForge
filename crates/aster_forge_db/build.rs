//! Build script: refuse to compile `aster_forge_db`'s test hooks into a release-profile build.
//!
//! The `test-support` feature (also implied by `database-container-tests`) makes `pause_point!`
//! live and exposes the `interleave` scenario API and commit-failure injection. Those hooks belong
//! in test binaries only. A product that enables the feature through its normal `[dependencies]`
//! instead of `[dev-dependencies]` gets them compiled into its shipping binary through Cargo
//! feature unification, so a release-profile build with the feature fails here.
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
//! # Source fingerprint
//!
//! The script also exports `ASTER_FORGE_DB_SOURCE_FINGERPRINT`, a hash of this build's sources and
//! enabled features, as `aster_forge_db::SOURCE_FINGERPRINT`. The Forge table migrations build
//! their tables from this crate's definitions, so test schema templates include it (through
//! `aster_forge_db_migration::forge_schema_fingerprint`) and are rebuilt whenever this build
//! could create a different schema, including when this crate comes from a path or `[patch]`.
//! Only this crate's sources and features are hashed: a change in another dependency that alters
//! the generated DDL (a patched `SeaQuery`, say) does not change it, so a product testing against
//! such a patch changes its own template fingerprint.
//!
//! # Escape hatch
//!
//! Release-profile *test* runs that legitimately need the feature (`cargo test --release`,
//! `cargo bench`) set `ASTER_FORGE_ALLOW_TEST_SUPPORT_IN_RELEASE=1`. Any other value is rejected
//! so a typo cannot silently disable the guard. The variable is test-only: never set it for a
//! build that produces a shipping artifact.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const FEATURE_ENV: &str = "CARGO_FEATURE_TEST_SUPPORT";
const ESCAPE_HATCH_ENV: &str = "ASTER_FORGE_ALLOW_TEST_SUPPORT_IN_RELEASE";
const SOURCE_FINGERPRINT_ENV: &str = "ASTER_FORGE_DB_SOURCE_FINGERPRINT";

fn main() {
    // Any explicit `rerun-if` directive replaces Cargo's default "rerun when any package file
    // changes", so name the script itself too. `PROFILE` and `CARGO_FEATURE_*` need no directive:
    // a different profile or feature set is already a separate build-script fingerprint.
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=src");
    println!("cargo::rerun-if-env-changed={ESCAPE_HATCH_ENV}");
    match source_fingerprint() {
        Ok(fingerprint) => {
            println!("cargo::rustc-env={SOURCE_FINGERPRINT_ENV}={fingerprint}");
        }
        Err(error) => {
            println!("cargo::error=cannot fingerprint the aster_forge_db sources: {error}");
        }
    }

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

/// One line per `cargo::error` directive: Cargo fails the build after the script exits and prints
/// every line, also for registry and git dependencies whose warnings it hides.
fn violation_message(escape_hatch: Option<&str>) -> Vec<String> {
    let mut lines = vec![
        "the test-only `test-support` feature of `aster_forge_db` is enabled in a release-profile \
         build"
            .to_owned(),
        "`test-support` (also implied by `database-container-tests`) compiles live pause points, \
         the `interleave` scenario API and commit-failure injection into the binary"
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

/// Hashes every file under `src/` (relative path and bytes, in path order) and the enabled
/// features of this build with FNV-1a-64, stable across toolchains and platforms.
fn source_fingerprint() -> std::io::Result<String> {
    fn collect(directory: &Path, files: &mut Vec<PathBuf>) -> std::io::Result<()> {
        for entry in fs::read_dir(directory)? {
            let path = entry?.path();
            if path.is_dir() {
                collect(&path, files)?;
            } else {
                files.push(path);
            }
        }
        Ok(())
    }
    fn write(hash: &mut u64, bytes: impl IntoIterator<Item = u8>) {
        for byte in bytes.into_iter().chain([0xff]) {
            *hash ^= u64::from(byte);
            *hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    let manifest_dir = env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| std::io::Error::other("CARGO_MANIFEST_DIR is not set"))?;
    let root = manifest_dir.join("src");
    let mut files = Vec::new();
    collect(&root, &mut files)?;
    let mut relative: Vec<(String, PathBuf)> = files
        .into_iter()
        .map(|file| {
            let name = file
                .strip_prefix(&root)
                .unwrap_or(&file)
                .components()
                .map(|part| part.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            (name, file)
        })
        .collect();
    relative.sort();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for (name, file) in relative {
        write(&mut hash, name.bytes());
        write(&mut hash, fs::read(file)?);
    }
    // Keys only: a non-UTF-8 value of an unrelated variable must not abort the build.
    let mut features: Vec<String> = env::vars_os()
        .filter_map(|(key, _)| {
            key.to_str()?
                .strip_prefix("CARGO_FEATURE_")
                .map(str::to_owned)
        })
        .collect();
    features.sort();
    for feature in features {
        write(&mut hash, feature.bytes());
    }
    Ok(format!("{hash:016x}"))
}
