//! Test-suite identity shared by container helpers.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// Identity of a test suite that namespaces shared container state.
///
/// `PostgreSQL`, `MySQL`, and Redis run one reusable container per checkout, shared by every
/// suite of that checkout. The suite name namespaces the process registry and its per-process
/// resources, so a suite only reclaims what its own exited processes left behind. Physical
/// names inside a shared server are not namespaced: per-test databases and Redis keys must be
/// unique within the checkout, and schema templates are locked per server and physical name,
/// so a second suite reusing a template name gets an ownership conflict instead of dropping the
/// first suite's template.
///
/// Mailpit is the exception: clearing and counting act on a whole mailbox, so each suite gets
/// its own Mailpit container. Parallel checkouts (for example git worktrees) of one repository
/// get separate containers, keyed by their Cargo workspace root.
#[derive(Debug, Clone)]
pub struct TestContainerSuite {
    name: String,
    state_dir: PathBuf,
    checkout: Arc<CheckoutIdentity>,
    #[cfg(unix)]
    pub(crate) directory: Arc<aster_forge_utils::state_directory::StateDirectory>,
}

impl TestContainerSuite {
    /// Creates a suite rooted at `<temp dir>/aster-testcontainers-<uid>-<name>` on Unix.
    /// Other platforms retain the suite-named temporary directory.
    ///
    /// The name becomes part of lock and state file names, so it must be non-empty ASCII
    /// alphanumeric or `-`.
    ///
    /// # Panics
    ///
    /// Panics when `name` is invalid or the suite state directory cannot be created.
    #[must_use]
    pub fn new(name: &str) -> Self {
        Self::with_checkout(name, CheckoutIdentity::current())
    }

    pub(crate) fn with_checkout(name: &str, checkout: Arc<CheckoutIdentity>) -> Self {
        assert!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
            "test container suite name must be non-empty ascii alphanumeric or '-': {name:?}"
        );
        #[cfg(unix)]
        let state_dir = std::env::temp_dir().join(format!(
            "aster-testcontainers-{}-{name}",
            rustix::process::geteuid().as_raw()
        ));
        #[cfg(not(unix))]
        let state_dir = std::env::temp_dir().join(format!("aster-testcontainers-{name}"));
        #[cfg(unix)]
        let directory = Arc::new(
            aster_forge_utils::state_directory::StateDirectory::open(&state_dir).unwrap_or_else(
                |error| {
                    panic!(
                        "unsafe test state directory {}: {error}",
                        state_dir.display()
                    )
                },
            ),
        );
        #[cfg(not(unix))]
        std::fs::create_dir_all(&state_dir).unwrap_or_else(|error| {
            panic!(
                "failed to create test container state dir {}: {error}",
                state_dir.display()
            )
        });
        Self {
            name: name.to_string(),
            state_dir,
            checkout,
            #[cfg(unix)]
            directory,
        }
    }

    /// Returns the suite name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the directory holding lock files and state JSON for this suite.
    #[must_use]
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    #[cfg(any(
        feature = "redis",
        feature = "redis-native-tls",
        feature = "postgres",
        feature = "postgres-native-tls",
        feature = "mysql",
        feature = "mysql-native-tls",
        feature = "smtp"
    ))]
    pub(crate) fn checkout(&self) -> &CheckoutIdentity {
        &self.checkout
    }

    #[cfg(any(
        feature = "postgres",
        feature = "postgres-native-tls",
        feature = "mysql",
        feature = "mysql-native-tls"
    ))]
    pub(crate) fn checkout_arc(&self) -> Arc<CheckoutIdentity> {
        self.checkout.clone()
    }

    pub(crate) fn lock_path(&self, service: &str) -> PathBuf {
        self.state_dir.join(format!(
            "{}-{}-{service}.lock",
            self.name,
            self.checkout.checkout()
        ))
    }

    pub(crate) fn state_path(&self, service: &str) -> PathBuf {
        self.state_dir.join(format!(
            "{}-{}-{service}.json",
            self.name,
            self.checkout.checkout()
        ))
    }

    pub(crate) fn fixture_lock_path(&self, fixture: &str) -> PathBuf {
        self.state_dir.join(format!(
            "{}-{}-fixture-{fixture}.lock",
            self.name,
            self.checkout.checkout()
        ))
    }

    pub(crate) fn fixture_state_path(&self, fixture: &str) -> PathBuf {
        self.state_dir.join(format!(
            "{}-{}-fixture-{fixture}.json",
            self.name,
            self.checkout.checkout()
        ))
    }
}

/// Repository and checkout that own the shared test containers of this process.
///
/// The checkout is the Cargo workspace root of the working directory (see
/// `cargo_workspace_root`), so all packages of one workspace share it even though Cargo runs each
/// test binary in its own package directory. A member that points at a workspace root outside
/// its ancestors through `package.workspace` is not followed and gets its own checkout (and
/// containers). The repository is the git common directory, which every worktree of one
/// clone shares; without git it falls back to the checkout. Both are recorded as container
/// labels: the checkout selects the shared container, the repository scopes idle reclamation to
/// sibling worktrees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CheckoutIdentity {
    repository: String,
    repository_name: String,
    checkout: String,
    checkout_path: String,
}

impl CheckoutIdentity {
    /// Returns the identity of the current working directory, resolved once per process.
    pub(crate) fn current() -> Arc<Self> {
        static CURRENT: OnceLock<Arc<CheckoutIdentity>> = OnceLock::new();
        CURRENT
            .get_or_init(|| {
                let working_directory = std::env::current_dir()
                    .and_then(|path| path.canonicalize())
                    .unwrap_or_else(|_| PathBuf::from("."));
                Arc::new(Self::detect(&working_directory))
            })
            .clone()
    }

    fn detect(working_directory: &Path) -> Self {
        let checkout_root = cargo_workspace_root(working_directory);
        let repository_root =
            git_common_directory(checkout_root).unwrap_or_else(|| checkout_root.to_path_buf());
        let repository_name = repository_display_name(&repository_root);
        Self {
            repository: stable_hash(repository_root.as_os_str().as_encoded_bytes()),
            repository_name,
            checkout: stable_hash(checkout_root.as_os_str().as_encoded_bytes()),
            checkout_path: checkout_root.display().to_string(),
        }
    }

    /// Builds an identity with explicit ids, used by tests that must only ever see containers
    /// they created themselves.
    #[cfg(all(
        test,
        any(
            feature = "redis",
            feature = "redis-native-tls",
            feature = "postgres",
            feature = "postgres-native-tls",
            feature = "mysql",
            feature = "mysql-native-tls",
            feature = "smtp"
        )
    ))]
    pub(crate) fn for_test(repository: &str, checkout: &str) -> Self {
        Self {
            repository: repository.to_owned(),
            repository_name: "forge-lifecycle-test".to_owned(),
            checkout: checkout.to_owned(),
            checkout_path: format!("/test/{checkout}"),
        }
    }

    /// Stable hash of the git common directory (or checkout root without git).
    #[cfg(any(
        feature = "redis",
        feature = "redis-native-tls",
        feature = "postgres",
        feature = "postgres-native-tls",
        feature = "mysql",
        feature = "mysql-native-tls",
        feature = "smtp"
    ))]
    pub(crate) fn repository(&self) -> &str {
        &self.repository
    }

    /// Human-readable repository name used as container-name prefix.
    #[cfg(any(
        feature = "redis",
        feature = "redis-native-tls",
        feature = "postgres",
        feature = "postgres-native-tls",
        feature = "mysql",
        feature = "mysql-native-tls",
        feature = "smtp"
    ))]
    pub(crate) fn repository_name(&self) -> &str {
        &self.repository_name
    }

    /// Stable hash of the checkout root.
    pub(crate) fn checkout(&self) -> &str {
        &self.checkout
    }

    /// Checkout root path, recorded as an informational label.
    #[cfg(any(
        feature = "redis",
        feature = "redis-native-tls",
        feature = "postgres",
        feature = "postgres-native-tls",
        feature = "mysql",
        feature = "mysql-native-tls",
        feature = "smtp"
    ))]
    pub(crate) fn checkout_path(&self) -> &str {
        &self.checkout_path
    }
}

/// Cargo workspace root of `directory`.
///
/// This is the nearest ancestor whose `Cargo.toml` declares a `[workspace]` table, else the
/// nearest ancestor with a `Cargo.toml`, else `directory` itself. `Cargo.lock` is not
/// evidence: a member directory can keep a stale lock file from before it joined the
/// workspace, while Cargo only uses the root's. An excluded package that declares its own
/// `[workspace]` (such as a standalone tool) is its own root. `package.workspace` is not read:
/// a member whose workspace root is not one of its ancestors resolves to its own manifest
/// directory, so it uses separate containers from the rest of that workspace.
fn cargo_workspace_root(directory: &Path) -> &Path {
    let declares_workspace = |candidate: &Path| {
        std::fs::read_to_string(candidate.join("Cargo.toml")).is_ok_and(|manifest| {
            manifest.lines().any(|line| {
                // A table header may carry a trailing comment (`[workspace] # shared`), inner
                // whitespace (`[ workspace ]`), or a quoted key (`["workspace"]`).
                let header = line
                    .split('#')
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .filter(|character| {
                        !character.is_whitespace() && !matches!(character, '"' | '\'')
                    })
                    .collect::<String>();
                header == "[workspace]" || header.starts_with("[workspace.")
            })
        })
    };
    directory
        .ancestors()
        .find(|candidate| declares_workspace(candidate))
        .or_else(|| {
            directory
                .ancestors()
                .find(|candidate| candidate.join("Cargo.toml").is_file())
        })
        .unwrap_or(directory)
}

/// Returns the git common directory for `start`, following worktree `.git` files.
fn git_common_directory(start: &Path) -> Option<PathBuf> {
    for directory in start.ancestors() {
        let marker = directory.join(".git");
        if marker.is_dir() {
            return marker.canonicalize().ok();
        }
        if marker.is_file() {
            let contents = std::fs::read_to_string(&marker).ok()?;
            let git_dir = directory.join(contents.trim().strip_prefix("gitdir:")?.trim());
            let common = std::fs::read_to_string(git_dir.join("commondir"))
                .map_or_else(|_| git_dir.clone(), |raw| git_dir.join(raw.trim()));
            return common.canonicalize().ok();
        }
    }
    None
}

/// Uses the directory that contains `.git` as the name, or the root itself without git.
fn repository_display_name(repository_root: &Path) -> String {
    let named = if repository_root
        .file_name()
        .is_some_and(|name| name == ".git")
    {
        repository_root.parent().unwrap_or(repository_root)
    } else {
        repository_root
    };
    let slug = named
        .file_name()
        .map(|name| name.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '-'
            }
        })
        .collect::<String>();
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        "repository".to_owned()
    } else {
        slug.chars().take(32).collect()
    }
}

/// FNV-1a 64-bit hash rendered as 16 hex digits.
///
/// Container names, labels, and state file names must agree between processes built by
/// different toolchains, so this deliberately avoids `DefaultHasher`, whose algorithm is
/// unspecified.
pub(crate) fn stable_hash(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

#[cfg(test)]
mod tests {
    use super::{CheckoutIdentity, TestContainerSuite, repository_display_name, stable_hash};
    use std::path::Path;

    #[test]
    fn suite_rejects_invalid_names() {
        for name in ["", "has space", "has/slash", "中文"] {
            let result = std::panic::catch_unwind(|| TestContainerSuite::new(name));
            assert!(result.is_err(), "suite name {name:?} should be rejected");
        }
    }

    #[test]
    fn suite_builds_checkout_scoped_state_paths() {
        let suite = TestContainerSuite::new("forge-test");
        assert_eq!(suite.name(), "forge-test");
        assert!(
            suite
                .state_dir()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with("forge-test")
        );
        assert_ne!(suite.lock_path("redis"), suite.state_path("redis"));
        assert_ne!(
            suite.fixture_lock_path("database-template"),
            suite.fixture_state_path("database-template")
        );
        assert!(
            suite
                .fixture_state_path("database-template")
                .file_name()
                .expect("fixture state path should have a file name")
                .to_string_lossy()
                .contains(CheckoutIdentity::current().checkout())
        );
    }

    #[test]
    fn workspace_packages_share_one_checkout_identity() {
        // An explicit layout, so the expected root does not come from the rule under test.
        let root = crate::temp::TestTempDir::new("checkout-identity");
        let root_path = root.join("workspace");
        let member = root_path.join("crates/member");
        let standalone = root_path.join("tools/standalone");
        std::fs::create_dir_all(&member).unwrap();
        std::fs::create_dir_all(&standalone).unwrap();
        std::fs::write(
            root_path.join("Cargo.toml"),
            "[workspace] # shared workspace\nmembers = [\"crates/member\"]\nexclude = [\"tools/standalone\"]\n",
        )
        .unwrap();
        std::fs::write(root_path.join("Cargo.lock"), "").unwrap();
        std::fs::write(member.join("Cargo.toml"), "[package]\nname = \"member\"\n").unwrap();
        // A stale lock file from before the member joined the workspace.
        std::fs::write(member.join("Cargo.lock"), "").unwrap();
        std::fs::write(
            standalone.join("Cargo.toml"),
            "[package]\nname = \"standalone\"\n\n[workspace]\n",
        )
        .unwrap();

        let from_member = CheckoutIdentity::detect(&member);
        let from_root = CheckoutIdentity::detect(&root_path);
        assert_eq!(from_member, from_root);
        assert_eq!(from_member.checkout().len(), 16);
        assert_eq!(from_member.checkout_path, root_path.display().to_string());

        // Quoted and spaced headers name the same table.
        for header in ["[\"workspace\"]", "[ workspace ]", "['workspace'] # quoted"] {
            std::fs::write(
                root_path.join("Cargo.toml"),
                format!("{header}\nmembers = [\"crates/member\"]\n"),
            )
            .unwrap();
            assert_eq!(
                CheckoutIdentity::detect(&member),
                CheckoutIdentity::detect(&root_path),
                "{header} must declare the workspace"
            );
        }

        let from_standalone = CheckoutIdentity::detect(&standalone);
        assert_eq!(
            from_standalone.checkout_path,
            standalone.display().to_string()
        );
        assert_ne!(from_standalone.checkout(), from_root.checkout());
    }

    #[test]
    fn repository_names_are_docker_safe_slugs() {
        assert_eq!(
            repository_display_name(Path::new("/work/AsterForge/.git")),
            "asterforge"
        );
        assert_eq!(
            repository_display_name(Path::new("/work/My Repo_2")),
            "my-repo-2"
        );
        assert_eq!(repository_display_name(Path::new("/")), "repository");
    }

    #[test]
    fn stable_hash_is_fixed_across_builds() {
        assert_eq!(stable_hash(b""), "cbf29ce484222325");
        assert_eq!(stable_hash(b"a"), "af63dc4c8601ec8c");
    }
}
