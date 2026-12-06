//! The build-script check that `aster_forge_db` compiles no database backend this crate lacks
//! (#293): a product that selects a backend on `aster_forge_db` alone fails to build, with an
//! error naming the feature to enable here; any selection made here builds.
//!
//! Each test drives a real `cargo check` against a fixture crate that depends on both crates by
//! path, as a product does, so the real `links` metadata and build scripts run. The fixture and
//! its target directory live under `CARGO_TARGET_TMPDIR`, shared by all cases and across runs.
//! The tests are ignored by default because the first run checks the whole dependency tree once
//! per feature selection; CI runs them in the `backend-links` set
//! (`cargo test -p aster_forge_db_migration --test backend_links -- --ignored`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// The error's first words for one backend, as the build script prints them.
fn refusal(backend: &str) -> String {
    format!(
        "aster_forge_db compiles the `{backend}` database backend but aster_forge_db_migration \
         does not"
    )
}

/// All cases share one fixture and target directory; Cargo's directory lock would serialize them
/// anyway.
static FIXTURE_LOCK: Mutex<()> = Mutex::new(());

struct Fixture {
    _guard: MutexGuard<'static, ()>,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let guard = FIXTURE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("aster_forge_db_migration_links");
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let database_dir = manifest_dir.join("../aster_forge_db");
        let workspace_lock = manifest_dir.join("../../Cargo.lock");

        // A product's two database dependencies, without defaults, and features that select
        // backends on either one.
        let manifest = format!(
            r#"[package]
name = "backend_links_fixture"
version = "0.0.0"
edition = "2024"
publish = false

# Not part of the Forge workspace even though it sits under its target directory.
[workspace]

[dependencies]
aster_forge_db = {{ path = {}, default-features = false }}
aster_forge_db_migration = {{ path = {}, default-features = false }}

[features]
db-sqlite = ["aster_forge_db/sqlite"]
db-postgres = ["aster_forge_db/postgres"]
db-mysql = ["aster_forge_db/mysql"]
migration-sqlite = ["aster_forge_db_migration/sqlite"]
migration-postgres = ["aster_forge_db_migration/postgres"]
migration-mysql = ["aster_forge_db_migration/mysql"]
"#,
            toml_string(&database_dir),
            toml_string(manifest_dir)
        );

        write_if_changed(&root.join("Cargo.toml"), manifest.as_bytes());
        write_if_changed(&root.join("src/lib.rs"), b"//! Backend-links fixture.\n");
        // Start from the workspace's resolution so the fixture builds the same dependency versions
        // without touching the network. Cargo then prunes the copy for the fixture, so it is
        // copied again only when the workspace lock changed since the last copy (kept next to
        // it). A packaged copy of this crate has no workspace lock; Cargo then resolves afresh.
        if let Ok(workspace) = fs::read(&workspace_lock) {
            let copied = root.join("Cargo.lock.workspace");
            if fs::read(&copied).ok().as_deref() != Some(workspace.as_slice()) {
                write_if_changed(&root.join("Cargo.lock"), &workspace);
                write_if_changed(&copied, &workspace);
            }
        }

        Self {
            _guard: guard,
            root,
        }
    }

    /// Runs `cargo check` on the fixture with `features` (comma-separated, may be empty).
    fn check(&self, features: &str) -> Outcome {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let Output { status, stderr, .. } = Command::new(cargo)
            .current_dir(&self.root)
            .args(["check", "--features", features, "--target-dir"])
            .arg(self.root.join("target"))
            .env("CARGO_TERM_COLOR", "never")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_TARGET_DIR")
            .output()
            .expect("run cargo on the fixture");
        Outcome {
            description: format!("cargo check --features {features:?}"),
            success: status.success(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        }
    }
}

struct Outcome {
    description: String,
    success: bool,
    stderr: String,
}

impl Outcome {
    fn assert_builds(&self) {
        assert!(
            self.success,
            "{} should build, but failed:\n{}",
            self.description, self.stderr
        );
    }

    /// Asserts the build failed because the migration crate lacks exactly `missing`, and that
    /// the error says where to select them.
    fn assert_refused(&self, missing: &[&str]) {
        assert!(
            !self.success,
            "{} should be refused, but built:\n{}",
            self.description, self.stderr
        );
        for backend in ["sqlite", "postgres", "mysql"] {
            assert_eq!(
                self.stderr.contains(&refusal(backend)),
                missing.contains(&backend),
                "{}: refusal of `{backend}` should be {}:\n{}",
                self.description,
                missing.contains(&backend),
                self.stderr
            );
        }
        for backend in missing {
            let advice =
                format!("enable its `{backend}` feature, which forwards to aster_forge_db");
            assert!(
                self.stderr.contains(&advice),
                "{}: stderr lacks {advice:?}:\n{}",
                self.description,
                self.stderr
            );
        }
    }
}

/// `path` as a TOML basic string, escaped by the TOML encoder (a checkout path may hold quotes).
fn toml_string(path: &Path) -> String {
    toml_edit::Value::from(path.display().to_string())
        .to_string()
        .trim()
        .to_owned()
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
fn a_backend_selected_on_aster_forge_db_alone_is_refused() {
    let fixture = Fixture::new();
    fixture.check("db-postgres").assert_refused(&["postgres"]);
    // Only the backends the migration crate lacks are named.
    fixture
        .check("db-sqlite,db-mysql,migration-sqlite")
        .assert_refused(&["mysql"]);
    fixture
        .check("db-sqlite,db-postgres,db-mysql")
        .assert_refused(&["sqlite", "postgres", "mysql"]);
}

#[test]
#[ignore = "builds a fixture crate with cargo; run with --ignored"]
fn backends_selected_on_the_migration_crate_build() {
    let fixture = Fixture::new();
    // The migration crate forwards each backend to aster_forge_db.
    fixture.check("migration-sqlite").assert_builds();
    // Selecting the same backend on both is the same selection.
    fixture
        .check("db-postgres,migration-postgres")
        .assert_builds();
    fixture
        .check("migration-sqlite,migration-postgres,migration-mysql")
        .assert_builds();
    // No backend anywhere builds; every URL then fails validation.
    fixture.check("").assert_builds();
}
