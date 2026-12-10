//! Planning every package on applicable resources, `DeltaV` dependencies and DASL discovery.

use super::*;

#[test]
fn every_package_plans_on_an_applicable_resource_and_projects_its_catalog() {
    let resources = [
        DavResourceState::Unmapped,
        DavResourceState::File,
        DavResourceState::Collection,
        DavResourceState::MountRoot,
        DavResourceState::Principal,
        DavResourceState::RedirectReference,
        DavResourceState::AddMemberEndpoint,
    ];
    for package in DavExtensionPackage::ALL {
        let descriptor = package.descriptor();
        let resource = resources
            .into_iter()
            .find(|resource| descriptor.resources.contains(*resource))
            .expect("every package has an applicable resource");
        let mut declaration = declaration(resource, &[DavMethod::Options]);
        declaration.extensions = descriptor.prerequisites.with(package);
        if declaration
            .extensions
            .contains(DavExtensionPackage::VersionControl)
        {
            declaration.versioning = DavVersioningCapabilities {
                state: DavVersioningState::CheckedIn,
                ..DavVersioningCapabilities::default()
            };
        }
        if package == DavExtensionPackage::Search {
            declaration.search = DavSearchCapabilities {
                grammars: &[DavSearchGrammar::BASICSEARCH],
            };
        }
        let snapshot = plan_capabilities::<Unlimited>(declaration).unwrap_or_else(|error| {
            panic!("package {package:?} on {resource:?} should plan: {error}")
        });
        assert!(snapshot.supports_extension(package));
        for property in descriptor.live_properties {
            if package != DavExtensionPackage::VersionControl
                || matches!(
                    property,
                    aster_forge_webdav::discovery::extension::DavLiveProperty::Comment
                        | aster_forge_webdav::discovery::extension::DavLiveProperty::CreatorDisplayName
                        | aster_forge_webdav::discovery::extension::DavLiveProperty::SupportedMethodSet
                        | aster_forge_webdav::discovery::extension::DavLiveProperty::SupportedLivePropertySet
                        | aster_forge_webdav::discovery::extension::DavLiveProperty::SupportedReportSet
                        | aster_forge_webdav::discovery::extension::DavLiveProperty::CheckedIn
                        | aster_forge_webdav::discovery::extension::DavLiveProperty::AutoVersion
                )
            {
                assert!(snapshot.supports_live_property(*property));
            }
        }
        for report in descriptor.reports {
            assert!(snapshot.supports_report(*report));
        }
        for method in descriptor.methods {
            if method.resources.contains(resource) {
                assert!(snapshot.supports(method.method));
            }
        }
    }
}

#[test]
fn maximum_compatible_package_set_plans_for_every_resource_state() {
    for resource in [
        DavResourceState::Unmapped,
        DavResourceState::File,
        DavResourceState::Collection,
        DavResourceState::MountRoot,
        DavResourceState::Principal,
        DavResourceState::RedirectReference,
        DavResourceState::AddMemberEndpoint,
    ] {
        let versioning_resource = DavExtensionPackage::VersionControl
            .descriptor()
            .resources
            .contains(resource);
        let packages = DavExtensionPackage::ALL
            .into_iter()
            .filter(|package| {
                package.descriptor().resources.contains(resource)
                    && (versioning_resource
                        || (*package != DavExtensionPackage::VersionControl
                            && !package
                                .descriptor()
                                .prerequisites
                                .contains(DavExtensionPackage::VersionControl)))
            })
            .fold(DavExtensionSet::empty(), DavExtensionSet::with);
        let mut declaration = declaration(resource, &[DavMethod::Options]);
        declaration.extensions = packages;
        if packages.contains(DavExtensionPackage::VersionControl) {
            declaration.versioning = DavVersioningCapabilities {
                state: DavVersioningState::CheckedIn,
                ..DavVersioningCapabilities::default()
            };
        }
        if packages.contains(DavExtensionPackage::Search) {
            declaration.search = DavSearchCapabilities {
                grammars: &[DavSearchGrammar::BASICSEARCH],
            };
        }
        let snapshot = plan_capabilities::<Unlimited>(declaration).unwrap_or_else(|error| {
            panic!("maximum package set on {resource:?} should plan: {error}")
        });
        assert_eq!(snapshot.extensions(), packages);
        assert_eq!(
            snapshot.extensions().iter().count(),
            packages.iter().count()
        );
    }
}

#[test]
fn deltav_dependencies_and_extension_only_methods_are_validated() {
    let mut workspace = declaration(DavResourceState::Collection, &[DavMethod::Options]);
    workspace.extensions = DavExtensionSet::from_packages(&[DavExtensionPackage::Workspace]);
    assert_eq!(
        plan_capabilities::<Unlimited>(workspace),
        Err(DavCapabilityPlanError::ExtensionMissingPrerequisite {
            package: DavExtensionPackage::Workspace,
            required: DavExtensionPackage::VersionControl,
        })
    );

    let mut incomplete = declaration(DavResourceState::Collection, &[DavMethod::Options]);
    incomplete.extensions = DavExtensionSet::from_packages(&[
        DavExtensionPackage::VersionControl,
        DavExtensionPackage::Workspace,
    ]);
    assert_eq!(
        plan_capabilities::<Unlimited>(incomplete),
        Err(DavCapabilityPlanError::ExtensionMissingPrerequisite {
            package: DavExtensionPackage::Workspace,
            required: DavExtensionPackage::CheckoutInPlace,
        })
    );

    let mut valid = declaration(
        DavResourceState::Unmapped,
        &[DavMethod::Options, DavMethod::VersionControl],
    );
    valid.extensions = DavExtensionSet::from_packages(&[
        DavExtensionPackage::VersionControl,
        DavExtensionPackage::CheckoutInPlace,
        DavExtensionPackage::VersionHistory,
        DavExtensionPackage::Workspace,
    ]);
    valid.versioning = DavVersioningCapabilities {
        state: DavVersioningState::Versionable,
        ..DavVersioningCapabilities::default()
    };
    let snapshot = plan_capabilities::<Unlimited>(valid).expect("complete workspace prerequisites");
    assert!(snapshot.supports(DavMethod::Mkworkspace));
    assert_eq!(
        snapshot.dav_header().expect("DAV header"),
        "1, version-control, checkout-in-place, version-history, workspace"
    );

    let method_without_package = declaration(
        DavResourceState::File,
        &[DavMethod::Options, DavMethod::VersionControl],
    );
    assert_eq!(
        plan_capabilities::<Unlimited>(method_without_package),
        Err(DavCapabilityPlanError::ExtensionMethodWithoutPackage {
            method: DavMethod::VersionControl,
        })
    );

    let mut immutable_with_method = declaration(
        DavResourceState::File,
        &[DavMethod::Options, DavMethod::VersionControl],
    );
    immutable_with_method.extensions =
        DavExtensionSet::from_packages(&[DavExtensionPackage::VersionControl]);
    immutable_with_method.versioning = DavVersioningCapabilities {
        state: DavVersioningState::Version,
        ..DavVersioningCapabilities::default()
    };
    assert_eq!(
        plan_capabilities::<Unlimited>(immutable_with_method),
        Err(DavCapabilityPlanError::VersionControlMethodNotApplicable)
    );

    let mut supported_but_disallowed = declaration(DavResourceState::File, &[DavMethod::Options]);
    supported_but_disallowed.extensions =
        DavExtensionSet::from_packages(&[DavExtensionPackage::VersionControl]);
    supported_but_disallowed.versioning = DavVersioningCapabilities {
        state: DavVersioningState::Versionable,
        ..DavVersioningCapabilities::default()
    };
    let supported_but_disallowed =
        plan_capabilities::<Unlimited>(supported_but_disallowed).expect("package support snapshot");
    assert!(supported_but_disallowed.supports(DavMethod::VersionControl));
    assert!(!supported_but_disallowed.allows(DavMethod::VersionControl));
    assert_eq!(
        supported_but_disallowed.body_policy(DavMethod::VersionControl, 64),
        Err(DavMethodGateError::MethodNotAllowed)
    );
}

#[test]
fn package_applicability_is_checked_before_discovery_is_rendered() {
    for (resource, package) in [
        (DavResourceState::File, DavExtensionPackage::CollectionSync),
        (
            DavResourceState::File,
            DavExtensionPackage::OrderedCollections,
        ),
        (
            DavResourceState::Collection,
            DavExtensionPackage::ExtendedMkcol,
        ),
        (DavResourceState::File, DavExtensionPackage::AddMember),
    ] {
        let mut declaration = declaration(resource, &[DavMethod::Options]);
        declaration.extensions = DavExtensionSet::from_packages(&[package]);
        assert_eq!(
            plan_capabilities::<Unlimited>(declaration),
            Err(DavCapabilityPlanError::ExtensionNotApplicable { package, resource })
        );
    }
}

#[test]
fn ordinary_post_does_not_imply_the_rfc_5995_add_member_package() {
    let ordinary = plan_capabilities::<Unlimited>(declaration(
        DavResourceState::File,
        &[DavMethod::Options, DavMethod::Post],
    ))
    .expect("product-specific POST");
    assert!(!ordinary.supports_extension(DavExtensionPackage::AddMember));
    assert_eq!(
        ordinary.body_policy(DavMethod::Post, 64),
        Ok(Some(
            aster_forge_webdav::wire::request::DavBodyPolicy::Stream
        ))
    );

    let mut add_member = declaration(
        DavResourceState::AddMemberEndpoint,
        &[DavMethod::Options, DavMethod::Post],
    );
    add_member.extensions = DavExtensionSet::from_packages(&[DavExtensionPackage::AddMember]);
    let add_member = plan_capabilities::<Unlimited>(add_member).expect("RFC 5995 endpoint");
    assert!(add_member.supports_extension(DavExtensionPackage::AddMember));
    assert_eq!(
        add_member.body_policy(DavMethod::Post, 64),
        Ok(Some(
            aster_forge_webdav::wire::request::DavBodyPolicy::Stream
        ))
    );
}

#[test]
fn search_generates_dasl_without_inventing_a_dav_token() {
    let mut search = declaration(
        DavResourceState::Collection,
        &[DavMethod::Options, DavMethod::Search],
    );
    search.extensions = DavExtensionSet::from_packages(&[DavExtensionPackage::Search]);
    assert_eq!(
        plan_capabilities::<Unlimited>(search.clone()),
        Err(DavCapabilityPlanError::SearchWithoutBasicSearch)
    );

    search.search = DavSearchCapabilities {
        grammars: &SEARCH_GRAMMARS,
    };
    let snapshot = plan_capabilities::<Unlimited>(search).expect("SEARCH discovery");
    assert_eq!(snapshot.dav_header().expect("class 1 only"), "1");
    assert_eq!(
        snapshot.dasl_header().expect("DASL header"),
        "<DAV:basicsearch>, <https://example.test/query>"
    );
    assert!(snapshot.supports(DavMethod::Search));
    assert!(snapshot.supports_live_property(
        aster_forge_webdav::discovery::extension::DavLiveProperty::SupportedQueryGrammarSet
    ));

    let invalid_grammars: [(&'static [DavSearchGrammar], DavCapabilityPlanError); 6] = [
        (
            &INVALID_SEARCH_CODED_URL,
            DavCapabilityPlanError::InvalidSearchGrammarCodedUrl {
                index: 1,
                coded_url: "bad grammar",
            },
        ),
        (
            &INVALID_SEARCH_CODED_URL_DELIMITER,
            DavCapabilityPlanError::InvalidSearchGrammarCodedUrl {
                index: 1,
                coded_url: "urn:valid,urn:other",
            },
        ),
        (
            &INVALID_SEARCH_NAMESPACE,
            DavCapabilityPlanError::InvalidSearchGrammarXmlNamespace {
                index: 1,
                xml_namespace: "bad namespace",
            },
        ),
        (
            &INVALID_SEARCH_LOCAL_NAME,
            DavCapabilityPlanError::InvalidSearchGrammarXmlLocalName {
                index: 1,
                xml_local_name: "has:prefix",
            },
        ),
        (
            &DUPLICATE_SEARCH_CODED_URL,
            DavCapabilityPlanError::DuplicateSearchGrammar {
                index: 1,
                previous_index: 0,
                coded_url: "DAV:basicsearch",
                xml_namespace: "DAV:",
                xml_local_name: "basicsearch",
            },
        ),
        (
            &DUPLICATE_SEARCH_XML_NAME,
            DavCapabilityPlanError::DuplicateSearchGrammar {
                index: 1,
                previous_index: 0,
                coded_url: "urn:other",
                xml_namespace: "DAV:",
                xml_local_name: "basicsearch",
            },
        ),
    ];
    for (grammars, expected) in invalid_grammars {
        let mut invalid = declaration(DavResourceState::Collection, &[DavMethod::Options]);
        invalid.extensions = DavExtensionSet::from_packages(&[DavExtensionPackage::Search]);
        invalid.search = DavSearchCapabilities { grammars };
        assert_eq!(
            plan_capabilities::<Unlimited>(invalid),
            Err(expected),
            "invalid grammar descriptors: {grammars:?}"
        );
    }
}

#[test]
fn snapshot_is_the_single_method_body_and_discovery_source() {
    let basic = plan_capabilities::<Unlimited>(declaration(
        DavResourceState::Unmapped,
        &[DavMethod::Options, DavMethod::Mkcol],
    ))
    .expect("plain MKCOL");
    assert_eq!(
        basic.body_policy(DavMethod::Mkcol, 64),
        Ok(Some(
            aster_forge_webdav::wire::request::DavBodyPolicy::Empty
        ))
    );

    let mut extended = declaration(
        DavResourceState::Unmapped,
        &[DavMethod::Options, DavMethod::Mkcol],
    );
    extended.extensions = DavExtensionSet::from_packages(&[DavExtensionPackage::ExtendedMkcol]);
    let extended = plan_capabilities::<Unlimited>(extended).expect("extended MKCOL");
    assert_eq!(
        extended.body_policy(DavMethod::Mkcol, 64),
        Ok(Some(
            aster_forge_webdav::wire::request::DavBodyPolicy::BoundedXml { maximum: 64 }
        ))
    );
    assert_eq!(
        extended.dav_header().expect("DAV header"),
        "1, extended-mkcol"
    );

    let mut sync = declaration(
        DavResourceState::Collection,
        &[DavMethod::Options, DavMethod::Report],
    );
    sync.extensions = DavExtensionSet::from_packages(&[DavExtensionPackage::CollectionSync]);
    let sync = plan_capabilities::<Unlimited>(sync).expect("collection sync");
    assert_eq!(
        sync.body_policy(DavMethod::Report, 128),
        Ok(Some(
            aster_forge_webdav::wire::request::DavBodyPolicy::BoundedXml { maximum: 128 }
        ))
    );
    assert!(sync.supports_report(DavReportType::SyncCollection));

    let mut acl = declaration(
        DavResourceState::Principal,
        &[DavMethod::Options, DavMethod::Report],
    );
    acl.extensions = DavExtensionSet::from_packages(&[DavExtensionPackage::AccessControl]);
    let acl = plan_capabilities::<Unlimited>(acl).expect("ACL report snapshot");
    assert_eq!(
        acl.body_policy(DavMethod::Report, 96),
        Ok(Some(
            aster_forge_webdav::wire::request::DavBodyPolicy::BoundedXml { maximum: 96 }
        ))
    );

    assert_eq!(
        sync.body_policy(DavMethod::Search, 128),
        Err(DavMethodGateError::MethodNotAllowed)
    );

    let get = plan_capabilities::<Unlimited>(declaration(
        DavResourceState::File,
        &[DavMethod::Options, DavMethod::Get],
    ))
    .expect("GET snapshot");
    for method in [DavMethod::Get, DavMethod::Head] {
        assert_eq!(
            get.body_policy(method, 128),
            Ok(Some(
                aster_forge_webdav::wire::request::DavBodyPolicy::Unused
            ))
        );
    }

    let mut patch = declaration(
        DavResourceState::File,
        &[DavMethod::Options, DavMethod::Patch],
    );
    patch.writes.private_update_range = DavPrivateUpdateRangeCapability::XUpdateRange {
        precondition: DavWritePrecondition::Optional,
    };
    let patch = plan_capabilities::<Unlimited>(patch).expect("PATCH snapshot");
    // The sabre/dav partial update streams its content into the range write
    // (https://sabre.io/dav/http-patch/), as a PUT does: the body policy says so, so a product
    // hands the transport's stream to `patch` without knowing the method.
    assert_eq!(
        patch.body_policy(DavMethod::Patch, 128),
        Ok(Some(
            aster_forge_webdav::wire::request::DavBodyPolicy::Stream
        ))
    );
}
