//! Removal of reusable suite containers whose checkout no longer exists.
//!
//! Reusable containers are named per checkout (see [`TestContainerSuite`]) and survive the test
//! run on purpose. Deleting a checkout or worktree used to leave its containers running forever.
//! Every reusable container therefore records its checkout directory and suite name in Docker
//! labels, and each shared container's `start` first removes the containers, with their
//! anonymous volumes, whose recorded checkout is gone.
//!
//! Safety rules, in order:
//!
//! - Only containers named `aster-test-<suite>-<instance>-<service>` whose labels carry the
//!   checkout and the matching suite are candidates. Unlabelled containers are never removed.
//! - A candidate is removed only when its checkout path is absolute and the filesystem reports it
//!   missing. Any error while checking (permissions, a relative path) keeps it.
//! - Removal treats "no such container" and "removal already in progress" as success, so suites
//!   starting at the same time never fail each other.
//!
//! The checkout path is a path on this machine, so the reaper assumes a local Docker daemon, the
//! only kind this crate supports.

#![expect(
    clippy::panic,
    reason = "test support: a broken test environment panics with a message (crate docs)"
)]

use crate::suite::TestContainerSuite;
use std::collections::HashMap;
use std::io;
use std::path::Path;
use testcontainers::bollard::Docker;
use testcontainers::bollard::errors::Error as DockerError;
use testcontainers::bollard::query_parameters::{
    ListContainersOptionsBuilder, RemoveContainerOptionsBuilder,
};

/// Docker label holding the absolute checkout directory a reusable container belongs to.
pub const CHECKOUT_LABEL: &str = "com.astercosm.forge.test.checkout";
/// Docker label holding the suite name a reusable container belongs to.
pub const SUITE_LABEL: &str = "com.astercosm.forge.test.suite";
/// Name prefix of every reusable suite container.
pub(crate) const CONTAINER_NAME_PREFIX: &str = "aster-test-";

/// What the reaper does with one listed container.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// Not a suite container, a live checkout's, or one whose checkout can't be judged.
    Keep,
    /// A labelled suite container whose recorded checkout no longer exists.
    Reap,
    /// An unlabelled container an older `aster_forge_test` created for this checkout. Starting
    /// the labelled replacement under the same name would conflict with it.
    ///
    /// TODO(1.0): this detects containers from before the suite labels; remove when no checkout
    /// still has an unlabelled suite container (#399).
    UnlabelledInCurrentCheckout,
}

/// Removes every suite container whose recorded checkout no longer exists, with its anonymous
/// volumes, and returns the names it removed.
///
/// Shared container helpers call this at the start of `start`; one Docker list call per start
/// keeps it cheap. Concurrent callers are safe: a container another caller already removed, or
/// is removing, counts as removed.
///
/// # Panics
///
/// Panics when Docker can't be reached or listed, when a removal fails for another reason, and
/// when this checkout still has unlabelled containers from an older `aster_forge_test`, which
/// would block the labelled replacements; each message names the command that fixes it.
#[expect(
    clippy::print_stderr,
    reason = "test support runs without a logging subscriber; the reaper reports what it removed on the test's stderr"
)]
pub async fn reap_orphaned_containers(suite: &TestContainerSuite) -> Vec<String> {
    let docker = testcontainers::core::client::docker_client_instance()
        .await
        .unwrap_or_else(|error| {
            panic!("failed to connect to Docker to reap orphaned test containers: {error}")
        });
    let filters = HashMap::from([("name", vec![CONTAINER_NAME_PREFIX])]);
    let containers = docker
        .list_containers(Some(
            ListContainersOptionsBuilder::new()
                .all(true)
                .filters(&filters)
                .build(),
        ))
        .await
        .unwrap_or_else(|error| panic!("failed to list test containers to reap: {error}"));

    let mut orphans = Vec::new();
    let mut unlabelled = Vec::new();
    for container in containers {
        let (Some(id), Some(name)) = (
            container.id,
            container
                .names
                .and_then(|names| names.into_iter().next())
                .map(|name| name.trim_start_matches('/').to_owned()),
        ) else {
            continue;
        };
        let labels = container.labels.unwrap_or_default();
        match verdict(&name, &labels, suite.instance(), Path::try_exists) {
            Verdict::Keep => {}
            Verdict::Reap => orphans.push((id, name)),
            Verdict::UnlabelledInCurrentCheckout => unlabelled.push(name),
        }
    }

    let mut removed = Vec::with_capacity(orphans.len());
    for (id, name) in orphans {
        remove_container(&docker, &id, &name).await;
        removed.push(name);
    }
    if !removed.is_empty() {
        eprintln!(
            "aster_forge_test: removed {} test container(s) whose checkout no longer exists: {}",
            removed.len(),
            removed.join(", ")
        );
    }
    assert!(
        unlabelled.is_empty(),
        "{}",
        unlabelled_message(suite.checkout(), &unlabelled)
    );
    removed
}

async fn remove_container(docker: &Docker, id: &str, name: &str) {
    let options = RemoveContainerOptionsBuilder::new()
        .force(true)
        .v(true)
        .build();
    match docker.remove_container(id, Some(options)).await {
        Ok(()) => {}
        Err(error) if removal_already_done(&error) => {}
        Err(error) => panic!(
            "failed to remove test container {name} whose checkout no longer exists: {error}; \
             remove it with `docker rm -f -v {name}`"
        ),
    }
}

/// Whether a removal error means another caller already removed, or is removing, the container.
fn removal_already_done(error: &DockerError) -> bool {
    matches!(
        error,
        DockerError::DockerResponseServerError {
            status_code: 404 | 409,
            ..
        }
    )
}

fn verdict(
    name: &str,
    labels: &HashMap<String, String>,
    current_instance: &str,
    checkout_exists: impl FnOnce(&Path) -> io::Result<bool>,
) -> Verdict {
    let Some(rest) = name.strip_prefix(CONTAINER_NAME_PREFIX) else {
        return Verdict::Keep;
    };
    let Some(checkout) = labels.get(CHECKOUT_LABEL) else {
        // `<suite>-<instance>-<service>`: the suite is non-empty, so the instance is always
        // preceded by a dash.
        return if rest.contains(&format!("-{current_instance}-")) {
            Verdict::UnlabelledInCurrentCheckout
        } else {
            Verdict::Keep
        };
    };
    let Some(suite) = labels.get(SUITE_LABEL) else {
        return Verdict::Keep;
    };
    if parse_container_name(name, suite).is_none() {
        return Verdict::Keep;
    }
    let checkout = Path::new(checkout);
    if !checkout.is_absolute() {
        return Verdict::Keep;
    }
    match checkout_exists(checkout) {
        Ok(false) => Verdict::Reap,
        Ok(true) | Err(_) => Verdict::Keep,
    }
}

/// Parses `aster-test-<suite>-<instance>-<service>` for a known suite into its instance and
/// service, where `<instance>` is 16 lowercase hex digits and `<service>` is non-empty.
pub(crate) fn parse_container_name<'a>(name: &'a str, suite: &str) -> Option<(&'a str, &'a str)> {
    let rest = name
        .strip_prefix(CONTAINER_NAME_PREFIX)?
        .strip_prefix(suite)?
        .strip_prefix('-')?;
    let (instance, service) = rest.split_once('-')?;
    let is_instance = instance.len() == 16
        && instance
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    (is_instance && !suite.is_empty() && !service.is_empty()).then_some((instance, service))
}

fn unlabelled_message(checkout: &Path, names: &[String]) -> String {
    format!(
        "this checkout ({}) has test containers created by an older aster_forge_test without the \
         {CHECKOUT_LABEL} label: {}. Their labelled replacements need the same names; remove \
         them once with `docker rm -f -v {}`, or remove every unlabelled test container as the \
         aster_forge_test documentation describes",
        checkout.display(),
        names.join(", "),
        names.join(" ")
    )
}

#[cfg(test)]
mod tests;
