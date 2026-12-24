#[expect(
    dead_code,
    reason = "Shared fixtures are used by separate integration test crates"
)]
mod support;
use forge_release::{
    model::{Metadata, Workspace},
    publish::validate_manifest,
};
use support::*;

#[test]
fn topology_survives_serialization_despite_reverse_alphabetical_names() {
    let workspace = graph(vec![
        package("zdep", vec![]),
        package("aconsumer", vec![dependency("zdep", None)]),
    ]);
    let plan = workspace
        .plan(&["aconsumer".into(), "zdep".into()], &[])
        .unwrap();
    assert_eq!(
        plan.publish_order
            .iter()
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>(),
        ["zdep", "aconsumer"]
    );
    let json = serde_json::to_string(&plan).unwrap();
    let decoded: forge_release::model::ReleasePlan = serde_json::from_str(&json).unwrap();
    assert_eq!(plan, decoded);
}
#[test]
fn dev_path_is_validation_only_even_when_followed_by_a_normal_edge() {
    let workspace = graph(vec![
        package("base", vec![]),
        package("dev", vec![dependency("base", Some("dev"))]),
        package("top", vec![dependency("dev", None)]),
        package("normal", vec![dependency("base", None)]),
    ]);
    let plan = workspace.plan(&["base".into()], &[]).unwrap();
    assert_eq!(
        plan.dev_only_impact
            .iter()
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>(),
        ["dev", "top"]
    );
    assert_eq!(plan.publish_order.len(), 1);
}
#[test]
fn normal_path_wins_over_alternative_dev_path() {
    let workspace = graph(vec![
        package("base", vec![]),
        package(
            "both",
            vec![
                dependency("base", Some("dev")),
                dependency("base", Some("build")),
            ],
        ),
    ]);
    assert!(
        workspace
            .plan(&["base".into()], &[])
            .unwrap()
            .dev_only_impact
            .is_empty()
    );
}
#[test]
fn versioned_dev_cycles_reject_publication_but_unversioned_dev_cycles_do_not() {
    let workspace = graph(vec![
        package("a", vec![dependency("z", Some("dev"))]),
        package("z", vec![dependency("a", None)]),
    ]);
    assert!(workspace.plan(&["a".into(), "z".into()], &[]).is_err());
    let mut unversioned = dependency("z", Some("dev"));
    unversioned.req = "*".into();
    let workspace = graph(vec![
        package("a", vec![unversioned]),
        package("z", vec![dependency("a", None)]),
    ]);
    assert!(workspace.plan(&["a".into(), "z".into()], &[]).is_ok());
}
#[test]
fn normal_cycles_unknown_roots_and_empty_plans_are_rejected() {
    let workspace = graph(vec![
        package("a", vec![dependency("z", None)]),
        package("z", vec![dependency("a", None)]),
    ]);
    assert!(workspace.plan(&["a".into(), "z".into()], &[]).is_err());
    assert!(workspace.plan(&["missing".into()], &[]).is_err());
    assert!(workspace.plan(&[], &[]).is_err());
    assert!(workspace.publish_order(&["missing".into()].into()).is_err());
}
#[test]
fn registry_dependency_with_identical_name_is_not_a_workspace_edge() {
    let mut remote = dependency("local", None);
    remote.path = None;
    let workspace = graph(vec![
        package("local", vec![]),
        package("consumer", vec![remote]),
    ]);
    assert_eq!(
        workspace
            .plan(&["local".into()], &[])
            .unwrap()
            .runtime_or_build_impact
            .len(),
        1
    );
}
#[test]
fn duplicate_package_names_and_stale_manifest_are_rejected() {
    let mut first = package("same", vec![]);
    first.id = "one".into();
    let mut second = first.clone();
    second.id = "two".into();
    assert!(
        Workspace::from_metadata(Metadata {
            packages: vec![first, second],
            workspace_members: vec!["one".into(), "two".into()]
        })
        .is_err()
    );
    let workspace = graph(vec![package("base", vec![])]);
    let mut manifest = forge_release::model::ReleaseManifest {
        format_version: forge_release::model::RELEASE_FORMAT_VERSION,
        base_commit: BASE_COMMIT.to_owned(),
        plan: workspace.plan(&["base".into()], &[]).unwrap(),
    };
    manifest.plan.changed[0].version = "9.0.0".into();
    assert!(validate_manifest(&workspace, &manifest).is_err());
    manifest.format_version = 1;
    assert!(validate_manifest(&workspace, &manifest).is_err());
    manifest.format_version = forge_release::model::RELEASE_FORMAT_VERSION;
    manifest.base_commit = "not-a-sha".into();
    assert!(validate_manifest(&workspace, &manifest).is_err());
}

#[test]
fn versioned_dev_dependency_precedes_consumer_even_in_dev_only_impact() {
    let workspace = graph(vec![
        package("aconsumer", vec![dependency("zsupport", Some("dev"))]),
        package("zsupport", vec![]),
    ]);
    let plan = workspace
        .plan(
            &["zsupport".into()],
            &["aconsumer".into(), "zsupport".into()],
        )
        .unwrap();
    assert_eq!(plan.dev_only_impact[0].name, "aconsumer");
    assert_eq!(
        plan.publish_order
            .iter()
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>(),
        ["zsupport", "aconsumer"]
    );
}

#[test]
fn release_cycles_reject_a_dev_only_cycle_and_name_its_edges() {
    let workspace = graph(vec![
        package("a", vec![dependency("z", Some("dev"))]),
        package("z", vec![dependency("a", Some("dev"))]),
        package("top", vec![dependency("a", None)]),
    ]);
    let cycles = workspace.release_cycles();
    assert_eq!(cycles.len(), 1);
    assert_eq!(cycles[0].crates, ["a", "z"]);
    let message = cycles[0].to_string();
    assert!(
        message.contains("a, z: a -> z (dev); z -> a (dev)."),
        "{message}"
    );
}

#[test]
fn release_cycles_count_unversioned_dev_edges_because_prepare_pins_them() {
    let mut unversioned = dependency("z", Some("dev"));
    unversioned.req = "*".into();
    let workspace = graph(vec![
        package("a", vec![unversioned]),
        package("z", vec![dependency("a", None)]),
    ]);
    let cycles = workspace.release_cycles();
    assert_eq!(cycles.len(), 1);
    assert!(
        cycles[0]
            .to_string()
            .contains("a -> z (dev); z -> a (normal)"),
        "{}",
        cycles[0]
    );
}

#[test]
fn release_cycles_list_every_kind_of_a_repeated_edge_and_every_cycle() {
    let workspace = graph(vec![
        package(
            "a",
            vec![dependency("b", None), dependency("b", Some("dev"))],
        ),
        package("b", vec![dependency("c", Some("build"))]),
        package("c", vec![dependency("a", Some("dev"))]),
        package("x", vec![dependency("y", Some("dev"))]),
        package("y", vec![dependency("x", None)]),
    ]);
    let rendered: Vec<_> = workspace
        .release_cycles()
        .iter()
        .map(|cycle| {
            cycle
                .edges
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(rendered.len(), 2, "{rendered:?}");
    assert!(rendered.contains(&vec![
        "a -> b (dev, normal)".to_owned(),
        "b -> c (build)".to_owned(),
        "c -> a (dev)".to_owned(),
    ]));
    assert!(rendered.contains(&vec![
        "x -> y (dev)".to_owned(),
        "y -> x (normal)".to_owned()
    ]));
}

#[test]
fn acyclic_graphs_and_unpublishable_members_have_no_release_cycle() {
    // A dev edge that closes no cycle, like a crate's tests on the test-support crate.
    let workspace = graph(vec![
        package("util", vec![]),
        package("support", vec![dependency("util", None)]),
        package(
            "base",
            vec![dependency("util", None), dependency("support", Some("dev"))],
        ),
        package(
            "top",
            vec![dependency("base", None), dependency("support", Some("dev"))],
        ),
    ]);
    assert!(workspace.release_cycles().is_empty());
    // A crate that is never published cannot block a release.
    let mut private = package("private", vec![dependency("a", None)]);
    private.publish = Some(Vec::new());
    let workspace = graph(vec![
        package("a", vec![dependency("private", Some("dev"))]),
        private,
    ]);
    assert!(workspace.release_cycles().is_empty());
}
