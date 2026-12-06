use super::{
    CHECKOUT_LABEL, SUITE_LABEL, Verdict, parse_container_name, removal_already_done,
    unlabelled_message, verdict,
};
use std::collections::HashMap;
use std::io;
use std::path::Path;
use testcontainers::bollard::errors::Error as DockerError;

const INSTANCE: &str = "0123456789abcdef";
const OTHER_INSTANCE: &str = "fedcba9876543210";

fn checkout_path() -> &'static str {
    if cfg!(windows) {
        r"C:\work\forge\crates\aster_forge_test"
    } else {
        "/work/forge/crates/aster_forge_test"
    }
}

fn labelled(suite: &str, checkout: &str) -> HashMap<String, String> {
    HashMap::from([
        (CHECKOUT_LABEL.to_owned(), checkout.to_owned()),
        (SUITE_LABEL.to_owned(), suite.to_owned()),
    ])
}

fn name(suite: &str, instance: &str, service: &str) -> String {
    format!("aster-test-{suite}-{instance}-{service}")
}

/// Checkout probes: the reaper decides from what the filesystem reports for the path.
fn missing() -> impl FnOnce(&Path) -> io::Result<bool> {
    |_| Ok(false)
}

fn exists() -> impl FnOnce(&Path) -> io::Result<bool> {
    |_| Ok(true)
}

fn unknown() -> impl FnOnce(&Path) -> io::Result<bool> {
    |_| Err(io::Error::from(io::ErrorKind::PermissionDenied))
}

fn never_checked() -> impl FnOnce(&Path) -> io::Result<bool> {
    |path| panic!("the checkout path {} must not be checked", path.display())
}

#[test]
fn labelled_container_with_a_missing_checkout_is_reaped() {
    let labels = labelled("aster-forge-auth", checkout_path());
    let name = name("aster-forge-auth", OTHER_INSTANCE, "postgres-shm-1g");
    assert_eq!(verdict(&name, &labels, INSTANCE, missing()), Verdict::Reap);
}

#[test]
fn labelled_container_of_the_current_checkout_is_reaped_only_when_missing() {
    let labels = labelled("forge", checkout_path());
    let name = name("forge", INSTANCE, "redis-fixed");
    assert_eq!(verdict(&name, &labels, INSTANCE, missing()), Verdict::Reap);
    assert_eq!(verdict(&name, &labels, INSTANCE, exists()), Verdict::Keep);
}

#[test]
fn labelled_container_with_an_existing_checkout_is_kept() {
    let labels = labelled("aster-forge-auth", checkout_path());
    let name = name("aster-forge-auth", OTHER_INSTANCE, "mysql");
    assert_eq!(verdict(&name, &labels, INSTANCE, exists()), Verdict::Keep);
}

#[test]
fn checkout_that_cannot_be_checked_is_kept() {
    let labels = labelled("aster-forge-auth", checkout_path());
    let name = name("aster-forge-auth", OTHER_INSTANCE, "mysql");
    assert_eq!(verdict(&name, &labels, INSTANCE, unknown()), Verdict::Keep);
}

#[test]
fn relative_or_empty_checkout_is_kept_without_checking() {
    for checkout in ["", ".", "crates/aster_forge_test"] {
        let labels = labelled("forge", checkout);
        let name = name("forge", OTHER_INSTANCE, "mysql");
        assert_eq!(
            verdict(&name, &labels, INSTANCE, never_checked()),
            Verdict::Keep,
            "checkout {checkout:?}"
        );
    }
}

#[test]
fn unlabelled_container_of_another_checkout_is_never_touched() {
    let name = name("aster-forge-auth", OTHER_INSTANCE, "mysql");
    assert_eq!(
        verdict(&name, &HashMap::new(), INSTANCE, never_checked()),
        Verdict::Keep
    );
}

#[test]
fn unlabelled_container_of_the_current_checkout_is_reported_not_removed() {
    let name = name("aster-forge-auth", INSTANCE, "mysql");
    assert_eq!(
        verdict(&name, &HashMap::new(), INSTANCE, never_checked()),
        Verdict::UnlabelledInCurrentCheckout
    );
}

#[test]
fn container_with_only_the_checkout_label_is_kept() {
    let labels = HashMap::from([(CHECKOUT_LABEL.to_owned(), checkout_path().to_owned())]);
    let name = name("forge", OTHER_INSTANCE, "mysql");
    assert_eq!(
        verdict(&name, &labels, INSTANCE, never_checked()),
        Verdict::Keep
    );
}

#[test]
fn labels_on_a_foreign_name_are_ignored() {
    let labels = labelled("forge", checkout_path());
    for name in [
        // Another tool's container that copied the labels.
        format!("postgres-forge-{OTHER_INSTANCE}-mysql"),
        // The suite label doesn't match the name.
        name("other-suite", OTHER_INSTANCE, "mysql"),
        // The instance isn't 16 lowercase hex digits.
        name("forge", "0123456789ABCDEF", "mysql"),
        name("forge", "0123", "mysql"),
        // No service.
        format!("aster-test-forge-{OTHER_INSTANCE}-"),
        format!("aster-test-forge-{OTHER_INSTANCE}"),
    ] {
        assert_eq!(
            verdict(&name, &labels, INSTANCE, never_checked()),
            Verdict::Keep,
            "name {name}"
        );
    }
}

#[test]
fn name_parsing_splits_dashed_suites_and_services() {
    assert_eq!(
        parse_container_name(
            &name(
                "aster-forge-db-migration-forge",
                INSTANCE,
                "postgres-shm-1g"
            ),
            "aster-forge-db-migration-forge"
        ),
        Some((INSTANCE, "postgres-shm-1g"))
    );
    assert_eq!(
        parse_container_name(&name("forge", INSTANCE, "redis-fixed"), "forge"),
        Some((INSTANCE, "redis-fixed"))
    );
    // A shorter suite that is a prefix of the real one doesn't parse.
    assert_eq!(
        parse_container_name(
            &name("aster-forge-db-migration-forge", INSTANCE, "mysql"),
            "aster-forge-db-migration"
        ),
        None
    );
    assert_eq!(
        parse_container_name(&name("forge", INSTANCE, "mysql"), ""),
        None
    );
}

#[test]
fn concurrent_removal_errors_count_as_removed() {
    for status_code in [404, 409] {
        assert!(removal_already_done(
            &DockerError::DockerResponseServerError {
                status_code,
                message: "gone".to_owned(),
            }
        ));
    }
    assert!(!removal_already_done(
        &DockerError::DockerResponseServerError {
            status_code: 500,
            message: "driver failed".to_owned(),
        }
    ));
}

#[test]
fn unlabelled_message_names_the_fix() {
    let message = unlabelled_message(
        Path::new(checkout_path()),
        &[
            "aster-test-a-0123456789abcdef-mysql".to_owned(),
            "aster-test-b-0123456789abcdef-redis-fixed".to_owned(),
        ],
    );
    assert!(message.contains(
        "docker rm -f -v aster-test-a-0123456789abcdef-mysql aster-test-b-0123456789abcdef-redis-fixed"
    ));
    assert!(message.contains(CHECKOUT_LABEL));
}
