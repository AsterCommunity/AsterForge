//! Data models used by the Forge release planner.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use semver::Version;
use serde::{Deserialize, Serialize};

/// Whether a command changes anything: a dry run checks and reports what it would do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunMode {
    DryRun,
    Apply,
}

/// The subset of cargo metadata needed by the planner.
#[derive(Debug, Deserialize)]
pub struct Metadata {
    pub packages: Vec<Package>,
    pub workspace_members: Vec<String>,
}

/// A workspace package and its declared dependencies.
#[derive(Clone, Debug, Deserialize)]
pub struct Package {
    pub id: String,
    pub name: String,
    pub version: String,
    pub manifest_path: PathBuf,
    pub publish: Option<Vec<String>>,
    #[serde(default)]
    pub dependencies: Vec<Dependency>,
}

/// A Cargo dependency declaration, including its dependency kind.
#[derive(Clone, Debug, Deserialize)]
pub struct Dependency {
    pub name: String,
    pub req: String,
    pub kind: Option<String>,
    pub path: Option<PathBuf>,
}

/// The parsed workspace package graph.
#[derive(Debug)]
pub struct Workspace {
    pub(crate) packages: BTreeMap<String, Package>,
    pub(crate) all_dependents: BTreeMap<String, BTreeSet<String>>,
    pub(crate) runtime_or_build_dependents: BTreeMap<String, BTreeSet<String>>,
}

/// One internal dependency of a publishable crate on another, with the Cargo kinds that declare
/// it (`normal`, `build`, `dev`). A release pins every such edge to an exact version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseEdge {
    pub from: String,
    pub to: String,
    pub kinds: BTreeSet<String>,
}

impl std::fmt::Display for ReleaseEdge {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kinds = self.kinds.iter().cloned().collect::<Vec<_>>().join(", ");
        write!(formatter, "{} -> {} ({kinds})", self.from, self.to)
    }
}

/// Publishable crates whose pinned dependencies form a cycle: crates.io needs every versioned
/// dependency, dev ones included, to exist before a crate naming it is published, so no release
/// can publish these crates together.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseCycle {
    /// The crates of the cycle, sorted.
    pub crates: Vec<String>,
    /// Every edge between them, sorted.
    pub edges: Vec<ReleaseEdge>,
}

impl std::fmt::Display for ReleaseCycle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let edges = self
            .edges
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ");
        write!(
            formatter,
            "dependency cycle among publishable crates {}: {edges}. No release can publish them \
             together (crates.io needs every versioned dependency, dev ones included, published \
             first, and prepare pins every internal path dependency); remove one edge, for a test \
             by moving it into the crate that depends on the other",
            self.crates.join(", ")
        )
    }
}

/// A package name and its current manifest version.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CrateVersion {
    pub name: String,
    pub version: String,
}

/// The release impact and dependency-first publishing order.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReleasePlan {
    pub changed: Vec<CrateVersion>,
    pub runtime_or_build_impact: Vec<CrateVersion>,
    pub dev_only_impact: Vec<CrateVersion>,
    pub publish_order: Vec<CrateVersion>,
}

/// The current `release-plan.json` format: anchored to the master commit it was prepared from.
pub const RELEASE_FORMAT_VERSION: u32 = 2;

/// Whether `value` is a full 40-character hexadecimal Git commit id.
#[must_use]
pub fn is_commit_sha(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The committed description that authorizes one release batch.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseManifest {
    pub format_version: u32,
    /// Master commit `prepare` ran on; regenerating after any master commit gives a new plan.
    pub base_commit: String,
    pub plan: ReleasePlan,
}

/// Registry versions for one package, sorted by SemVer precedence.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RegistryVersions(pub Vec<Version>, pub BTreeSet<Version>);

impl RegistryVersions {
    /// Return the highest published version, including yanked versions.
    pub fn latest(&self) -> Option<&Version> {
        self.0.iter().max()
    }

    /// Check whether the exact version already exists in the registry.
    pub fn contains(&self, version: &Version) -> bool {
        self.0.iter().any(|published| published == version)
    }
}

/// One consistency problem found by the release preflight.
#[derive(Debug)]
pub struct ReleaseIssue(pub String);

impl std::fmt::Display for ReleaseIssue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}
