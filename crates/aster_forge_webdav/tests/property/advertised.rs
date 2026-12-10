//! The `supported-*` discovery properties advertise exactly what the capability snapshot allows,
//! and computing them reads nothing the snapshot already answers.

use super::*;

fn versioning_snapshot(
    state: aster_forge_webdav::discovery::capability::DavVersioningState,
) -> DavCapabilitySnapshot {
    let mut declaration = DavCapabilityDeclaration::new(
        DavResourceState::File,
        DavMethodSet::from_methods(&[DavMethod::Options, DavMethod::Propfind]),
    );
    declaration.compliance.class1 = true;
    declaration.extensions = DavExtensionSet::from_packages(&[DavExtensionPackage::VersionControl]);
    declaration.versioning = aster_forge_webdav::discovery::capability::DavVersioningCapabilities {
        state,
        ..aster_forge_webdav::discovery::capability::DavVersioningCapabilities::default()
    };
    plan_capabilities::<Unlimited>(declaration).expect("versioning snapshot")
}

/// The typed children of one `supported-*` set: `<supported-x><wrapper><name/></wrapper>`.
fn advertised_names(snapshot: &DavCapabilitySnapshot, property: &str) -> Vec<String> {
    let item = build_live_propfind_item(
        "/file".to_owned(),
        snapshot,
        &DavPropfindRequest::Prop(vec![dav_property(property)]),
        &DefaultValues,
        aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default(),
    )
    .expect("discovery item");
    let element = property_element(&item, 200, property);
    let mut names = element
        .child_elements()
        .map(|supported| {
            let wrapper = supported.child_elements().next().expect("wrapper");
            wrapper
                .child_elements()
                .next()
                .expect("typed child")
                .name
                .clone()
        })
        .collect::<Vec<_>>();
    names.sort_unstable();
    names
}

/// RFC 3253 §3.1.5: `DAV:supported-report-set` identifies the reports that are supported by the
/// resource, so it lists exactly the reports the snapshot's REPORT gate admits.
#[test]
fn rfc3253_3_1_5_supported_report_set_lists_only_reports_the_snapshot_allows() {
    use aster_forge_webdav::discovery::capability::DavVersioningState::{CheckedIn, Versionable};

    for state in [Versionable, CheckedIn] {
        let snapshot = versioning_snapshot(state);
        let mut expected = DavReportType::ALL
            .into_iter()
            .filter(|report| snapshot.supports_report(*report))
            .map(|report| report.local_name().to_owned())
            .collect::<Vec<_>>();
        expected.sort_unstable();
        assert_eq!(
            advertised_names(&snapshot, "supported-report-set"),
            expected,
            "{state:?}"
        );
    }
    let versionable = advertised_names(&versioning_snapshot(Versionable), "supported-report-set");
    assert!(
        !versionable.contains(&"version-tree".to_owned()),
        "{versionable:?}"
    );
    assert!(
        versionable.contains(&"expand-property".to_owned()),
        "{versionable:?}"
    );
}

/// The RFC 4918 properties every class 1 resource resolves as live.
const BASE_LIVE_PROPERTIES: [&str; 10] = [
    "creationdate",
    "displayname",
    "getcontentlanguage",
    "getcontentlength",
    "getcontenttype",
    "getetag",
    "getlastmodified",
    "lockdiscovery",
    "resourcetype",
    "supportedlock",
];

/// RFC 3253 §3.1.4: `DAV:supported-live-property-set` identifies the live properties supported by
/// the resource: the base RFC 4918 properties and the extension properties the snapshot allows,
/// the same set PROPFIND resolves as live.
#[test]
fn rfc3253_3_1_4_supported_live_property_set_lists_only_properties_the_snapshot_allows() {
    use aster_forge_webdav::discovery::capability::DavVersioningState::{
        CheckedIn, CheckedOut, Version, Versionable,
    };

    for state in [Versionable, CheckedIn, CheckedOut, Version] {
        let snapshot = versioning_snapshot(state);
        let mut expected = BASE_LIVE_PROPERTIES.map(str::to_owned).to_vec();
        expected.extend(
            DavLiveProperty::ALL
                .into_iter()
                .filter(|property| snapshot.supports_live_property(*property))
                .map(|property| property.local_name().to_owned()),
        );
        expected.sort_unstable();
        expected.dedup();
        assert_eq!(
            advertised_names(&snapshot, "supported-live-property-set"),
            expected,
            "{state:?}"
        );
    }
    let versionable = advertised_names(
        &versioning_snapshot(Versionable),
        "supported-live-property-set",
    );
    assert!(
        !versionable.contains(&"checked-in".to_owned()),
        "{versionable:?}"
    );
    let checked_in = advertised_names(
        &versioning_snapshot(CheckedIn),
        "supported-live-property-set",
    );
    assert!(
        checked_in.contains(&"checked-in".to_owned()),
        "{checked_in:?}"
    );
    assert!(
        !checked_in.contains(&"checked-out".to_owned()),
        "{checked_in:?}"
    );
}

/// RFC 4918 §15.10: `DAV:supportedlock` lists the lock capabilities of the resource, which the
/// snapshot's locking capability decides; no lock record is needed to compute it.
#[test]
fn rfc4918_15_10_supportedlock_needs_no_lock_records() {
    let snapshot = live_snapshot();
    let supported_lock = live_property_requirements(
        &snapshot,
        &DavPropfindRequest::Prop(vec![dav_property("supportedlock")]),
    );
    assert!(!supported_lock.locks, "{supported_lock:?}");
    let discovery = live_property_requirements(
        &snapshot,
        &DavPropfindRequest::Prop(vec![dav_property("lockdiscovery")]),
    );
    assert!(discovery.locks, "{discovery:?}");
}

/// RFC 4918 §15.10 with §6.1/§6.2: a class 2 resource lists exclusive and shared write locks; a
/// resource without locking lists none.
#[test]
fn rfc4918_15_10_supportedlock_follows_the_locking_capability() {
    let mut class2 = DavCapabilityDeclaration::new(
        DavResourceState::File,
        DavMethodSet::from_methods(&[
            DavMethod::Options,
            DavMethod::Propfind,
            DavMethod::Lock,
            DavMethod::Unlock,
        ]),
    );
    class2.compliance.class1 = true;
    class2.locking = DavLockingCapability::Class2;
    let class2 = plan_capabilities::<Unlimited>(class2).expect("class 2 snapshot");
    let mut scopes = advertised_names(&class2, "supportedlock");
    scopes.dedup();
    assert_eq!(scopes, ["exclusive", "shared"]);

    let class1 = snapshot_for(DavResourceState::File, &[]);
    assert_eq!(
        advertised_names(&class1, "supportedlock"),
        Vec::<String>::new()
    );
}
