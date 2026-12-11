//! Container reaping against a real Docker daemon: a labelled container whose checkout was
//! deleted is removed with its anonymous volume, while a live checkout's container and an
//! unlabelled container survive, also when two suites reap at once.
#![cfg_attr(
    feature = "containers",
    expect(clippy::string_slice, reason = "test code: a panic fails the test")
)]
#![cfg(feature = "containers")]

use aster_forge_test::reap::{CHECKOUT_LABEL, SUITE_LABEL, reap_orphaned_containers};
use aster_forge_test::suite::TestContainerSuite;
use aster_forge_test::temp::TestTempDir;
use std::path::Path;
use testcontainers::bollard::Docker;
use testcontainers::bollard::errors::Error as DockerError;
use testcontainers::bollard::query_parameters::InspectContainerOptions;
use testcontainers::core::ContainerAsync;
use testcontainers::core::client::docker_client_instance;
use testcontainers::{GenericImage, ImageExt, ReuseDirective, runners::AsyncRunner};

const SUITE: &str = "forge-test-reap";

/// A random instance id, so concurrent runs and the real checkout never share a name.
fn random_instance() -> String {
    aster_forge_utils::id::new_uuid().replace('-', "")[..16].to_owned()
}

/// Starts a redis container named `name`, labelled for `checkout` when given.
///
/// `ReuseDirective::Never` containers are removed when their handle drops, also when an
/// assertion fails; `Always` ones outlive the handle, as the shared suite containers do.
async fn start_container(
    name: &str,
    checkout: Option<&Path>,
    reuse: ReuseDirective,
) -> ContainerAsync<GenericImage> {
    let mut request = GenericImage::new("redis", "7-alpine")
        .with_container_name(name)
        .with_reuse(reuse);
    if let Some(checkout) = checkout {
        request = request.with_labels([
            (CHECKOUT_LABEL, checkout.to_str().unwrap().to_owned()),
            (SUITE_LABEL, SUITE.to_owned()),
        ]);
    }
    request
        .start()
        .await
        .unwrap_or_else(|error| panic!("failed to start {name}: {error}"))
}

async fn exists(docker: &Docker, name: &str) -> bool {
    match docker
        .inspect_container(name, None::<InspectContainerOptions>)
        .await
    {
        Ok(_) => true,
        Err(DockerError::DockerResponseServerError {
            status_code: 404, ..
        }) => false,
        Err(error) => panic!("failed to inspect {name}: {error}"),
    }
}

async fn anonymous_volumes(docker: &Docker, name: &str) -> Vec<String> {
    docker
        .inspect_container(name, None::<InspectContainerOptions>)
        .await
        .unwrap()
        .mounts
        .unwrap_or_default()
        .into_iter()
        .filter_map(|mount| mount.name)
        .collect()
}

#[tokio::test]
async fn deleted_checkout_containers_are_reaped_and_others_survive() {
    let docker = docker_client_instance().await.unwrap();
    let suite = TestContainerSuite::new(SUITE);

    let deleted = TestTempDir::new("reap-deleted-checkout");
    let deleted_path = deleted.path().to_path_buf();
    let live = TestTempDir::new("reap-live-checkout");

    // Labelled for a checkout that is deleted below. If the test fails before the reap, the next
    // reap removes it.
    let orphan = format!("aster-test-{SUITE}-{}-orphan", random_instance());
    drop(start_container(&orphan, Some(&deleted_path), ReuseDirective::Always).await);
    let survivor = format!("aster-test-{SUITE}-{}-live", random_instance());
    let _survivor = start_container(&survivor, Some(live.path()), ReuseDirective::Never).await;
    let unlabelled = format!("aster-test-{SUITE}-{}-unlabelled", random_instance());
    let _unlabelled = start_container(&unlabelled, None, ReuseDirective::Never).await;
    // This checkout's own container, labelled the way the shared container helpers label theirs.
    let current_service = format!("current-{}", random_instance());
    let current = suite.container_name(&current_service);
    // Removed when the handle drops instead, also when an assertion fails.
    let _current = suite
        .reusable_container(GenericImage::new("redis", "7-alpine"), &current_service)
        .with_reuse(ReuseDirective::Never)
        .start()
        .await
        .unwrap();
    let orphan_volumes = anonymous_volumes(&docker, &orphan).await;
    assert!(
        !orphan_volumes.is_empty(),
        "redis declares a /data volume, so the orphan should have an anonymous volume"
    );

    // Every checkout still exists: nothing is reaped.
    let removed = reap_orphaned_containers(&suite).await;
    assert!(!removed.contains(&orphan), "{removed:?}");
    assert!(exists(&docker, &orphan).await);

    drop(deleted);
    assert!(!deleted_path.exists());

    // Two suites reaping at once both succeed, whichever of them removes the orphan.
    let (first, second) = tokio::join!(
        reap_orphaned_containers(&suite),
        reap_orphaned_containers(&suite)
    );
    let reported = first
        .iter()
        .chain(&second)
        .filter(|name| **name == orphan)
        .count();
    assert!(reported >= 1, "first: {first:?}, second: {second:?}");
    assert!(!exists(&docker, &orphan).await);
    for volume in &orphan_volumes {
        assert!(
            matches!(
                docker.inspect_volume(volume).await,
                Err(DockerError::DockerResponseServerError {
                    status_code: 404,
                    ..
                })
            ),
            "anonymous volume {volume} should be removed with the orphan"
        );
    }

    for kept in [&survivor, &unlabelled, &current] {
        assert!(exists(&docker, kept).await, "{kept} should survive");
    }
}
