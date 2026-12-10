//! Method, extension and resource sets, the descriptor catalog and class/locking prerequisites.

use super::*;

#[test]
fn method_set_covers_every_extension_without_duplicates_or_heap_backing() {
    let set = DavMethodSet::from_methods(&DavMethod::ALL);
    assert_eq!(set.iter().count(), 33);
    let operations = [
        DavOperation::Options,
        DavOperation::Get,
        DavOperation::Head,
        DavOperation::Post,
        DavOperation::Put,
        DavOperation::Patch,
        DavOperation::Delete,
        DavOperation::Mkcol,
        DavOperation::Copy,
        DavOperation::Move,
        DavOperation::Propfind,
        DavOperation::Proppatch,
        DavOperation::Lock,
        DavOperation::Unlock,
        DavOperation::Acl,
        DavOperation::Report,
        DavOperation::VersionControl,
        DavOperation::Checkout,
        DavOperation::Checkin,
        DavOperation::Uncheckout,
        DavOperation::Mkworkspace,
        DavOperation::Update,
        DavOperation::Label,
        DavOperation::Merge,
        DavOperation::BaselineControl,
        DavOperation::Mkactivity,
        DavOperation::Search,
        DavOperation::Orderpatch,
        DavOperation::Mkredirectref,
        DavOperation::Updateredirectref,
        DavOperation::Bind,
        DavOperation::Unbind,
        DavOperation::Rebind,
    ];
    for (method, operation) in DavMethod::ALL.into_iter().zip(operations) {
        assert!(set.contains(method));
        assert_eq!(DavMethod::from_name(method.as_str()), Some(method));
        assert_eq!(method.operation(), operation);
    }
    assert_eq!(
        DavMethodSet::from_methods(&[
            DavMethod::Search,
            DavMethod::Options,
            DavMethod::Search,
            DavMethod::Acl,
        ])
        .render(),
        "OPTIONS, ACL, SEARCH"
    );
    assert!(DavMethodSet::empty().is_empty());
    assert!(DavMethodSet::from_methods(&[DavMethod::Options]).is_subset_of(set));
    assert!(!set.is_subset_of(DavMethodSet::from_methods(&[DavMethod::Options])));
}

#[test]
fn descriptor_table_matches_every_package_index() {
    for package in DavExtensionPackage::ALL {
        assert_eq!(
            package.descriptor().package,
            package,
            "descriptor index mismatch for {package:?}"
        );
    }
}

#[test]
fn compact_extension_and_resource_sets_cover_set_algebra_boundaries() {
    let versioning = DavExtensionSet::from_packages(&[DavExtensionPackage::VersionControl]);
    let quota = DavExtensionSet::from_packages(&[DavExtensionPackage::Quota]);
    let combined = versioning.union(quota);
    assert!(DavExtensionSet::empty().is_empty());
    assert!(combined.contains_all(versioning));
    assert!(quota.is_subset_of(combined));
    assert!(!combined.is_subset_of(quota));

    let resources = DavResourceStateSet::from_states(&[
        DavResourceState::Unmapped,
        DavResourceState::File,
        DavResourceState::Collection,
        DavResourceState::MountRoot,
        DavResourceState::Principal,
        DavResourceState::RedirectReference,
        DavResourceState::AddMemberEndpoint,
    ]);
    for resource in [
        DavResourceState::Unmapped,
        DavResourceState::File,
        DavResourceState::Collection,
        DavResourceState::MountRoot,
        DavResourceState::Principal,
        DavResourceState::RedirectReference,
        DavResourceState::AddMemberEndpoint,
    ] {
        assert!(resources.contains(resource));
    }
    let content = DavResourceStateSet::from_states(&[
        DavResourceState::File,
        DavResourceState::Collection,
        DavResourceState::MountRoot,
    ]);
    let content_or_unmapped = content.union(DavResourceStateSet::from_states(&[
        DavResourceState::Unmapped,
    ]));
    assert!(content_or_unmapped.contains(DavResourceState::Unmapped));
    assert!(content_or_unmapped.contains(DavResourceState::File));
    assert!(!content_or_unmapped.contains(DavResourceState::Principal));
}

#[test]
fn search_grammar_constructor_preserves_the_independent_http_and_xml_names() {
    let grammar = DavSearchGrammar::new("urn:query", "urn:query:xml", "query");
    assert_eq!(grammar.coded_url, "urn:query");
    assert_eq!(grammar.xml_namespace, "urn:query:xml");
    assert_eq!(grammar.xml_local_name, "query");
}

#[test]
fn planner_preserves_all_target_kinds_and_normalizes_head_from_get() {
    for resource in [
        DavResourceState::Unmapped,
        DavResourceState::File,
        DavResourceState::Collection,
        DavResourceState::MountRoot,
        DavResourceState::Principal,
        DavResourceState::RedirectReference,
        DavResourceState::AddMemberEndpoint,
    ] {
        let snapshot = plan_capabilities::<Unlimited>(declaration(
            resource,
            &[DavMethod::Options, DavMethod::Get],
        ))
        .expect("basic declaration");
        assert_eq!(snapshot.declaration().resource, resource);
        assert!(snapshot.allows(DavMethod::Head));
        assert_eq!(snapshot.allow_header(), "OPTIONS, GET, HEAD");
    }

    assert_eq!(
        plan_capabilities::<Unlimited>(declaration(DavResourceState::File, &[DavMethod::Get])),
        Err(DavCapabilityPlanError::OptionsMissing)
    );
    assert_eq!(
        plan_capabilities::<Unlimited>(declaration(
            DavResourceState::File,
            &[DavMethod::Options, DavMethod::Head],
        )),
        Err(DavCapabilityPlanError::HeadWithoutGet)
    );
}

#[test]
fn class_three_requires_only_class_one_and_remains_independent_from_locking() {
    let ordinary = plan_capabilities::<Unlimited>(DavCapabilityDeclaration::new(
        DavResourceState::File,
        DavMethodSet::from_methods(&[DavMethod::Options]),
    ))
    .expect("ordinary HTTP capability declaration");
    assert!(ordinary.dav_header().is_none());
    assert!(ordinary.dasl_header().is_none());

    let mut class3_without_class1 = DavCapabilityDeclaration::new(
        DavResourceState::File,
        DavMethodSet::from_methods(&[DavMethod::Options]),
    );
    class3_without_class1.compliance.class3 = true;
    assert_eq!(
        plan_capabilities::<Unlimited>(class3_without_class1),
        Err(DavCapabilityPlanError::Class3WithoutClass1)
    );

    let mut class_one_and_three = declaration(DavResourceState::File, &[DavMethod::Options]);
    class_one_and_three.compliance.class3 = true;
    assert_eq!(
        plan_capabilities::<Unlimited>(class_one_and_three)
            .expect("DAV classes 1 and 3")
            .dav_header()
            .expect("DAV header"),
        "1, 3"
    );

    let mut all_three_classes = declaration(
        DavResourceState::File,
        &[DavMethod::Options, DavMethod::Lock, DavMethod::Unlock],
    );
    all_three_classes.compliance.class3 = true;
    all_three_classes.locking = DavLockingCapability::Class2;
    assert_eq!(
        plan_capabilities::<Unlimited>(all_three_classes)
            .expect("DAV classes 1, 2 and 3")
            .dav_header()
            .expect("DAV header"),
        "1, 2, 3"
    );
}

#[test]
fn locking_still_requires_the_complete_class_two_surface() {
    let mut without_class1 = DavCapabilityDeclaration::new(
        DavResourceState::File,
        DavMethodSet::from_methods(&[DavMethod::Options, DavMethod::Lock, DavMethod::Unlock]),
    );
    without_class1.locking = DavLockingCapability::Class2;
    assert_eq!(
        plan_capabilities::<Unlimited>(without_class1),
        Err(DavCapabilityPlanError::Class2WithoutClass1)
    );

    let mut missing_unlock = declaration(
        DavResourceState::File,
        &[DavMethod::Options, DavMethod::Lock],
    );
    missing_unlock.locking = DavLockingCapability::Class2;
    assert_eq!(
        plan_capabilities::<Unlimited>(missing_unlock),
        Err(DavCapabilityPlanError::Class2WithoutLockMethods)
    );

    assert_eq!(
        plan_capabilities::<Unlimited>(declaration(
            DavResourceState::File,
            &[DavMethod::Options, DavMethod::Lock, DavMethod::Unlock],
        )),
        Err(DavCapabilityPlanError::LockMethodsWithoutClass2)
    );
}

#[test]
fn descriptor_catalog_has_exact_tokens_and_separate_deltav_packages() {
    let all = DavExtensionSet::from_packages(&DavExtensionPackage::ALL);
    assert_eq!(all.iter().count(), 22);
    let mut properties = Vec::new();
    let mut reports = Vec::new();
    for package in DavExtensionPackage::ALL {
        for property in package.descriptor().live_properties {
            assert!(
                !properties.contains(property),
                "duplicate live-property descriptor: {property:?}"
            );
            properties.push(*property);
        }
        for report in package.descriptor().reports {
            assert!(
                !reports.contains(report),
                "duplicate REPORT descriptor: {report:?}"
            );
            reports.push(*report);
        }
    }
    let tokens = all
        .iter()
        .filter_map(|package| package.descriptor().dav_token)
        .collect::<Vec<_>>();
    assert_eq!(
        tokens,
        [
            "access-control",
            "version-control",
            "checkout-in-place",
            "version-history",
            "workspace",
            "update",
            "label",
            "working-resource",
            "merge",
            "baseline",
            "activity",
            "version-controlled-collection",
            "extended-mkcol",
            "ordered-collections",
            "redirectrefs",
            "bind",
        ]
    );
    for package in [
        DavExtensionPackage::Search,
        DavExtensionPackage::Quota,
        DavExtensionPackage::CollectionSync,
        DavExtensionPackage::CurrentPrincipal,
        DavExtensionPackage::AddMember,
        DavExtensionPackage::Prefer,
    ] {
        assert_eq!(package.descriptor().dav_token, None);
    }
    assert!(
        DavExtensionPackage::Workspace
            .descriptor()
            .prerequisites
            .contains(DavExtensionPackage::CheckoutInPlace)
    );
    assert!(
        DavExtensionPackage::Workspace
            .descriptor()
            .prerequisites
            .contains(DavExtensionPackage::VersionHistory)
    );
}
