//! Discovery and live-property rendering from the capability snapshot.

use super::*;

#[test]
fn discovery_properties_are_generated_from_the_same_snapshot() {
    let snapshot = live_snapshot();
    let item = build_live_propfind_item(
        "/documents/".to_owned(),
        &snapshot,
        &DavPropfindRequest::Prop(vec![
            dav_property("supported-method-set"),
            dav_property("supported-live-property-set"),
            dav_property("supported-report-set"),
            dav_property("supported-query-grammar-set"),
        ]),
        &Values::default(),
        aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default(),
    )
    .expect("discovery item");

    let methods = property_element(&item, 200, "supported-method-set")
        .to_bytes()
        .expect("method XML");
    let methods = String::from_utf8(methods).expect("UTF-8 method XML");
    assert!(methods.contains("name=\"SEARCH\""), "{methods}");
    assert!(methods.contains("name=\"REPORT\""), "{methods}");
    assert!(methods.contains("name=\"VERSION-CONTROL\""), "{methods}");

    let live = String::from_utf8(
        property_element(&item, 200, "supported-live-property-set")
            .to_bytes()
            .expect("live XML"),
    )
    .expect("UTF-8 live XML");
    assert!(live.contains("quota-used-bytes"), "{live}");
    assert!(live.contains("sync-token"), "{live}");
    assert!(live.contains("add-member"), "{live}");

    let reports = String::from_utf8(
        property_element(&item, 200, "supported-report-set")
            .to_bytes()
            .expect("report XML"),
    )
    .expect("UTF-8 report XML");
    assert!(reports.contains("version-tree"), "{reports}");
    assert!(reports.contains("sync-collection"), "{reports}");

    let grammars = String::from_utf8(
        property_element(&item, 200, "supported-query-grammar-set")
            .to_bytes()
            .expect("grammar XML"),
    )
    .expect("UTF-8 grammar XML");
    assert!(grammars.contains("basicsearch"), "{grammars}");
    assert!(grammars.contains("custom-query"), "{grammars}");
    assert!(
        grammars.contains("xmlns=\"https://example.test/search/xml\""),
        "{grammars}"
    );
    assert!(!grammars.contains("custom-query</D:"), "{grammars}");
}

#[test]
fn report_discovery_covers_every_typed_report_once() {
    let snapshot = snapshot_for(
        DavResourceState::Collection,
        &[
            DavExtensionPackage::AccessControl,
            DavExtensionPackage::VersionControl,
            DavExtensionPackage::VersionHistory,
            DavExtensionPackage::Merge,
            DavExtensionPackage::Baseline,
            DavExtensionPackage::Activity,
            DavExtensionPackage::CollectionSync,
        ],
    );
    let item = build_live_propfind_item(
        "/reports/".to_owned(),
        &snapshot,
        &DavPropfindRequest::Prop(vec![dav_property("supported-report-set")]),
        &DefaultValues,
        aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default(),
    )
    .expect("complete report catalog");
    let property = property_element(&item, 200, "supported-report-set");
    let mut actual = property
        .child_elements()
        .map(|supported| {
            assert_eq!(supported.name, "supported-report");
            let mut report_wrappers = supported.child_elements();
            let report = report_wrappers.next().expect("report wrapper");
            assert!(
                report_wrappers.next().is_none(),
                "each supported-report must contain exactly one report wrapper"
            );
            assert_eq!(report.name, "report");
            let mut report_types = report.child_elements();
            let report_type = report_types.next().expect("typed report");
            assert!(
                report_types.next().is_none(),
                "each report wrapper must contain exactly one typed report"
            );
            report_type.name.clone()
        })
        .collect::<Vec<_>>();
    let mut expected = DavReportType::ALL
        .map(|report| report.local_name().to_owned())
        .to_vec();
    actual.sort_unstable();
    expected.sort_unstable();
    assert_eq!(actual, expected);
}

#[test]
fn resource_type_and_optional_standard_values_follow_resource_state() {
    for (resource, status, child) in [
        (DavResourceState::Unmapped, 404, None),
        (DavResourceState::File, 200, None),
        (DavResourceState::Collection, 200, Some("collection")),
        (DavResourceState::MountRoot, 200, Some("collection")),
        (DavResourceState::Principal, 200, Some("principal")),
        (
            DavResourceState::RedirectReference,
            200,
            Some("redirectref"),
        ),
        (DavResourceState::AddMemberEndpoint, 200, None),
    ] {
        let snapshot = snapshot_for(resource, &[]);
        let item = build_live_propfind_item(
            "/target".to_owned(),
            &snapshot,
            &DavPropfindRequest::Prop(vec![dav_property("resourcetype")]),
            &DefaultValues,
            aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default(),
        )
        .expect("resource type");
        assert_eq!(property_names(&item, status), ["resourcetype"]);
        if let Some(child) = child {
            let xml = String::from_utf8(
                property_element(&item, status, "resourcetype")
                    .to_bytes()
                    .expect("resource type XML"),
            )
            .expect("UTF-8 resource type XML");
            assert!(xml.contains(child), "resource {resource:?}: {xml}");
        }
    }

    let file_quota = snapshot_for(DavResourceState::File, &[DavExtensionPackage::Quota]);
    let values = Values {
        quota: None,
        ..Values::default()
    };
    let item = build_live_propfind_item(
        "/file".to_owned(),
        &file_quota,
        &DavPropfindRequest::Prop(vec![
            dav_property("quota-used-bytes"),
            dav_property("getlastmodified"),
        ]),
        &values,
        aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default(),
    )
    .expect("optional file values");
    assert_eq!(property_names(&item, 404), ["quota-used-bytes"]);

    let empty = build_live_propfind_item(
        "/file".to_owned(),
        &snapshot_for(DavResourceState::File, &[]),
        &DavPropfindRequest::Prop(vec![dav_property("getlastmodified")]),
        &DefaultValues,
        aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default(),
    )
    .expect("missing last-modified");
    assert_eq!(property_names(&empty, 404), ["getlastmodified"]);
}

#[test]
fn class_two_supported_lock_and_empty_namespace_search_grammar_are_rendered() {
    static GRAMMARS: [DavSearchGrammar; 2] = [
        DavSearchGrammar::BASICSEARCH,
        DavSearchGrammar::new("urn:no-namespace", "", "query"),
    ];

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
    let supported_lock = build_live_propfind_item(
        "/file".to_owned(),
        &class2,
        &DavPropfindRequest::Prop(vec![dav_property("supportedlock")]),
        &DefaultValues,
        aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default(),
    )
    .expect("supported lock");
    let xml = String::from_utf8(
        property_element(&supported_lock, 200, "supportedlock")
            .to_bytes()
            .expect("supported lock XML"),
    )
    .expect("UTF-8 supported lock XML");
    assert!(xml.contains("lockentry"), "{xml}");

    let mut search = DavCapabilityDeclaration::new(
        DavResourceState::Collection,
        DavMethodSet::from_methods(&[DavMethod::Options, DavMethod::Propfind]),
    );
    search.compliance.class1 = true;
    search.extensions = DavExtensionSet::from_packages(&[DavExtensionPackage::Search]);
    search.search = DavSearchCapabilities {
        grammars: &GRAMMARS,
    };
    let search = plan_capabilities::<Unlimited>(search).expect("SEARCH snapshot");
    let item = build_live_propfind_item(
        "/search/".to_owned(),
        &search,
        &DavPropfindRequest::Prop(vec![dav_property("supported-query-grammar-set")]),
        &DefaultValues,
        aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default(),
    )
    .expect("query grammar discovery");
    let xml = String::from_utf8(
        property_element(&item, 200, "supported-query-grammar-set")
            .to_bytes()
            .expect("query grammar XML"),
    )
    .expect("UTF-8 query grammar XML");
    assert!(xml.contains("<query"), "{xml}");
    assert!(!xml.contains("xmlns=\"\""), "{xml}");
}

#[test]
fn propname_omits_an_empty_success_group() {
    let snapshot = plan_capabilities::<Unlimited>(DavCapabilityDeclaration::new(
        DavResourceState::Unmapped,
        DavMethodSet::from_methods(&[DavMethod::Options, DavMethod::Propfind]),
    ))
    .expect("unmapped non-DAV snapshot");
    let item = build_live_propfind_item(
        "/missing".to_owned(),
        &snapshot,
        &DavPropfindRequest::PropName,
        &DefaultValues,
        aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default(),
    )
    .expect("empty propname item");
    assert_eq!(
        item.propstats,
        [] as [aster_forge_webdav::wire::xml::response::DavPropStat; 0]
    );
}

#[test]
fn metadata_is_read_once_per_propfind_item() {
    struct CountingValues {
        calls: AtomicUsize,
        metadata: Meta,
    }

    impl DavLivePropertyValueSnapshot for CountingValues {
        type Metadata = Meta;

        fn metadata(&self) -> Option<&Meta> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Some(&self.metadata)
        }

        fn display_name(&self) -> Option<&str> {
            Some("documents")
        }
    }

    let values = CountingValues {
        calls: AtomicUsize::new(0),
        metadata: Meta {
            is_dir: true,
            content_type: Some("httpd/unix-directory".to_owned()),
            ..Meta::default()
        },
    };
    build_live_propfind_item(
        "/documents/".to_owned(),
        &live_snapshot(),
        &DavPropfindRequest::Prop(vec![
            dav_property("displayname"),
            dav_property("getcontenttype"),
        ]),
        &values,
        aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default(),
    )
    .expect("metadata-backed properties");
    assert_eq!(values.calls.load(Ordering::Relaxed), 1);
}

struct RecordingProvider {
    calls: Mutex<Vec<DavLivePropertyRequirements>>,
    values: Values,
}

struct FailingProvider;

impl DavLivePropertyProvider for FailingProvider {
    type Values = DefaultValues;

    fn live_property_values(
        &self,
        _path: &aster_forge_webdav::path::DavPath,
        _requirements: DavLivePropertyRequirements,
    ) -> impl std::future::Future<Output = Result<Self::Values, DavBackendError>> {
        std::future::ready(Err(DavBackendError::new(DavBackendErrorKind::Internal)))
    }
}

impl DavLivePropertyProvider for RecordingProvider {
    type Values = Values;

    fn live_property_values(
        &self,
        _path: &aster_forge_webdav::path::DavPath,
        requirements: DavLivePropertyRequirements,
    ) -> impl std::future::Future<Output = Result<Self::Values, DavBackendError>> {
        self.calls.lock().expect("calls").push(requirements);
        std::future::ready(Ok(self.values.clone()))
    }
}

#[test]
fn canonical_provider_entrypoint_fetches_one_snapshot_per_resource() {
    let snapshot = live_snapshot();
    let provider = RecordingProvider {
        calls: Mutex::new(Vec::new()),
        values: Values::default(),
    };
    let path = aster_forge_webdav::path::DavPath::new("/documents/").expect("path");
    let item = futures::executor::block_on(build_live_propfind_item_with_provider(
        &provider,
        &path,
        "/documents/".to_owned(),
        &snapshot,
        &DavPropfindRequest::Prop(vec![
            dav_property("quota-used-bytes"),
            dav_property("quota-available-bytes"),
        ]),
        aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default(),
    ))
    .expect("provider item");
    assert_eq!(property_names(&item, 200).len(), 2);
    assert_eq!(
        provider.calls.lock().expect("calls").as_slice(),
        &[DavLivePropertyRequirements {
            quota: true,
            ..DavLivePropertyRequirements::default()
        }]
    );

    let error = futures::executor::block_on(build_live_propfind_item_with_provider(
        &FailingProvider,
        &path,
        "/documents/".to_owned(),
        &snapshot,
        &DavPropfindRequest::PropName,
        aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default(),
    ))
    .expect_err("backend failure");
    assert_eq!(
        error,
        DavLivePropertyEvaluationError::Backend(DavBackendError::new(
            DavBackendErrorKind::Internal
        ))
    );
}
