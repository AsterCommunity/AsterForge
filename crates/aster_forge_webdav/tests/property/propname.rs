//! PROPFIND `propname`: RFC 4918 §9.1 returns property names only, so the provider is asked for
//! exactly the value groups some name depends on, and the response bytes stay fixed.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// A product snapshot that only answers the value groups the requirements selected, as a product
/// that honors `DavLivePropertyRequirements` would. A name that silently read an unselected group
/// would vanish from the response and break the golden bodies below.
struct GatedValues {
    values: Values,
    locks: Vec<aster_forge_webdav::ports::backend::DavLock>,
    requirements: DavLivePropertyRequirements,
}

impl DavLivePropertyValueSnapshot for GatedValues {
    type Metadata = Meta;

    fn metadata(&self) -> Option<&Meta> {
        self.requirements
            .metadata
            .then(|| self.values.metadata())
            .flatten()
    }

    fn display_name(&self) -> Option<&str> {
        self.requirements
            .metadata
            .then(|| self.values.display_name())
            .flatten()
    }

    fn active_locks(&self) -> DavActiveLocks<'_> {
        if self.requirements.locks {
            DavActiveLocks::new(&self.locks, SystemTime::UNIX_EPOCH, "/")
        } else {
            DavActiveLocks::none()
        }
    }

    fn dead_properties(&self) -> &[DavProp] {
        if self.requirements.dead_properties {
            self.values.dead_properties()
        } else {
            &[]
        }
    }

    fn quota(&self) -> Option<DavQuotaSnapshot> {
        self.requirements
            .quota
            .then(|| self.values.quota())
            .flatten()
    }

    fn current_principal(&self) -> Option<DavCurrentPrincipal<'_>> {
        self.requirements
            .current_principal
            .then(|| self.values.current_principal())
            .flatten()
    }

    fn sync_token(&self) -> Option<&str> {
        self.requirements
            .sync_token
            .then(|| self.values.sync_token())
            .flatten()
    }

    fn add_member_href(&self) -> Option<&str> {
        self.requirements
            .add_member
            .then(|| self.values.add_member_href())
            .flatten()
    }

    fn extension_value(&self, property: DavLiveProperty) -> Option<&DavXmlElement> {
        self.requirements
            .extension_values
            .then(|| self.values.extension_value(property))
            .flatten()
    }
}

struct GatedProvider {
    values: Values,
    calls: Mutex<Vec<DavLivePropertyRequirements>>,
}

impl GatedProvider {
    fn new(values: Values) -> Self {
        Self {
            values,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<DavLivePropertyRequirements> {
        self.calls.lock().expect("calls").clone()
    }
}

impl DavLivePropertyProvider for GatedProvider {
    type Values = GatedValues;

    fn live_property_values(
        &self,
        _path: &aster_forge_webdav::path::DavPath,
        requirements: DavLivePropertyRequirements,
    ) -> impl std::future::Future<Output = Result<Self::Values, DavBackendError>> {
        self.calls.lock().expect("calls").push(requirements);
        std::future::ready(Ok(GatedValues {
            values: self.values.clone(),
            locks: vec![sample_lock()],
            requirements,
        }))
    }
}

fn sample_lock() -> aster_forge_webdav::ports::backend::DavLock {
    aster_forge_webdav::ports::backend::DavLock {
        token: "urn:uuid:propname-lock".to_owned(),
        path: DavPath::new("/documents/").expect("lock root"),
        creator: None,
        owner: None,
        timeout_at: Some(SystemTime::UNIX_EPOCH + Duration::from_mins(2)),
        scope: DavLockScope::Exclusive,
        depth: DavTreeDepth::Zero,
    }
}

fn propname_item(
    provider: &GatedProvider,
    snapshot: &DavCapabilitySnapshot,
) -> aster_forge_webdav::wire::xml::response::DavMultiStatusItem {
    let path = aster_forge_webdav::path::DavPath::new("/documents/").expect("path");
    futures::executor::block_on(build_live_propfind_item_with_provider(
        provider,
        &path,
        "/documents/".to_owned(),
        snapshot,
        &DavPropfindRequest::PropName,
        aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default(),
    ))
    .expect("propname item")
}

/// Lists the `propname` names a product returning only the `requirements` groups produces.
fn gated_names(
    snapshot: &DavCapabilitySnapshot,
    values: Values,
    requirements: DavLivePropertyRequirements,
) -> Vec<String> {
    let gated = GatedValues {
        values,
        locks: vec![sample_lock()],
        requirements,
    };
    let item = build_live_propfind_item(
        "/documents/".to_owned(),
        snapshot,
        &DavPropfindRequest::PropName,
        &gated,
        aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default(),
    )
    .expect("propname item");
    property_names(&item, 200)
        .into_iter()
        .map(str::to_owned)
        .collect()
}

fn propname_body(snapshot: &DavCapabilitySnapshot, values: Values) -> String {
    let provider = GatedProvider::new(values);
    let item = propname_item(&provider, snapshot);
    let response = property_multistatus_response(vec![item]).expect("multistatus");
    let DavResponseBody::Bytes(body) = response.body else {
        panic!("propname multistatus is a byte body");
    };
    String::from_utf8(body.to_vec()).expect("UTF-8 multistatus")
}

fn extension_collection() -> DavCapabilitySnapshot {
    snapshot_for(
        DavResourceState::Collection,
        &[
            DavExtensionPackage::AccessControl,
            DavExtensionPackage::VersionControl,
            DavExtensionPackage::CollectionSync,
        ],
    )
}

fn extension_values() -> Values {
    Values {
        extensions: vec![
            (
                DavLiveProperty::Comment,
                dav_property_text_element(&dav_property("comment"), "project files"),
            ),
            (
                DavLiveProperty::Owner,
                dav_property_text_element(&dav_property("owner"), "alice"),
            ),
        ],
        ..Values::default()
    }
}

fn snapshot_without_class1() -> DavCapabilitySnapshot {
    plan_capabilities::<Unlimited>(DavCapabilityDeclaration::new(
        DavResourceState::Collection,
        DavMethodSet::from_methods(&[DavMethod::Options, DavMethod::Propfind]),
    ))
    .expect("non-DAV collection snapshot")
}

#[test]
fn propname_bodies_match_the_golden_responses() {
    let infinite_quota = Values {
        quota: Some(DavQuotaSnapshot {
            used_bytes: 400,
            available_bytes: None,
        }),
        ..Values::default()
    };
    for (fixture, snapshot, values, expected) in [
        (
            "every value group",
            live_snapshot(),
            Values::default(),
            GOLDEN_EVERY_VALUE_GROUP,
        ),
        (
            "infinite quota",
            live_snapshot(),
            infinite_quota,
            GOLDEN_INFINITE_QUOTA,
        ),
        (
            "class-1 file",
            snapshot_for(DavResourceState::File, &[]),
            Values::default(),
            GOLDEN_CLASS1_FILE,
        ),
        (
            "extension values",
            extension_collection(),
            extension_values(),
            GOLDEN_EXTENSION_VALUES,
        ),
        (
            "no class 1",
            snapshot_without_class1(),
            Values::default(),
            GOLDEN_WITHOUT_CLASS1,
        ),
    ] {
        assert_eq!(propname_body(&snapshot, values), expected, "{fixture}");
    }
}

#[test]
fn propname_on_a_class1_snapshot_requests_no_lock_records() {
    let snapshot = snapshot_for(DavResourceState::File, &[]);
    assert!(snapshot.declaration().compliance.class1);
    let provider = GatedProvider::new(Values::default());
    let item = propname_item(&provider, &snapshot);

    let calls = provider.calls();
    assert_eq!(calls.len(), 1, "one batch fetch per resource");
    assert!(
        !calls[0].locks,
        "RFC 4918 §9.1: propname renders no lockdiscovery value"
    );
    // RFC 4918 §15.8: a lock-capable resource has the name even with zero locks.
    let names = property_names(&item, 200);
    assert!(names.contains(&"lockdiscovery"), "{names:?}");
    assert!(names.contains(&"supportedlock"), "{names:?}");
}

#[test]
fn propname_requests_exactly_the_groups_some_name_depends_on() {
    assert_eq!(
        live_property_requirements(&live_snapshot(), &DavPropfindRequest::PropName),
        DavLivePropertyRequirements {
            metadata: true,
            dead_properties: true,
            quota: true,
            extension_values: true,
            ..DavLivePropertyRequirements::default()
        }
    );
}

#[test]
fn each_kept_requirement_gates_the_name_it_decides() {
    type Disable = fn(&mut DavLivePropertyRequirements);
    let cases: [(&str, DavCapabilitySnapshot, Values, Disable); 5] = [
        (
            "getcontenttype",
            snapshot_for(DavResourceState::File, &[]),
            Values::default(),
            |requirements| requirements.metadata = false,
        ),
        (
            "color",
            snapshot_for(DavResourceState::File, &[]),
            Values::default(),
            |requirements| requirements.dead_properties = false,
        ),
        (
            "quota-available-bytes",
            live_snapshot(),
            Values::default(),
            |requirements| requirements.quota = false,
        ),
        (
            "quota-used-bytes",
            live_snapshot(),
            Values::default(),
            |requirements| requirements.quota = false,
        ),
        (
            "owner",
            extension_collection(),
            extension_values(),
            |requirements| requirements.extension_values = false,
        ),
    ];
    for (name, snapshot, values, disable) in cases {
        let required = live_property_requirements(&snapshot, &DavPropfindRequest::PropName);
        let names = gated_names(&snapshot, values.clone(), required);
        assert!(
            names.iter().any(|listed| listed == name),
            "{name} is listed when propname fetches its group: {names:?}"
        );
        let mut without = required;
        disable(&mut without);
        let names = gated_names(&snapshot, values, without);
        assert!(
            !names.iter().any(|listed| listed == name),
            "{name} depends on the group propname fetches for it: {names:?}"
        );
    }
}

#[test]
fn propname_skips_quota_and_extension_values_when_no_catalog_name_reads_them() {
    let snapshot = snapshot_for(
        DavResourceState::Collection,
        &[
            DavExtensionPackage::CurrentPrincipal,
            DavExtensionPackage::CollectionSync,
            DavExtensionPackage::AddMember,
        ],
    );
    let requirements = live_property_requirements(&snapshot, &DavPropfindRequest::PropName);
    assert_eq!(
        requirements,
        DavLivePropertyRequirements {
            metadata: true,
            dead_properties: true,
            ..DavLivePropertyRequirements::default()
        }
    );
    let names = gated_names(&snapshot, Values::default(), requirements);
    for name in ["current-user-principal", "sync-token", "add-member"] {
        assert!(
            names.iter().any(|listed| listed == name),
            "{name} is decided by the snapshot: {names:?}"
        );
    }
}

const GOLDEN_EVERY_VALUE_GROUP: &str = concat!(
    r#"<D:multistatus xmlns:D="DAV:"><D:response><D:href>/documents/</D:href>"#,
    r#"<D:propstat>"#,
    r#"<D:prop>"#,
    r#"<D:creationdate/>"#,
    r#"<D:displayname/>"#,
    r#"<D:getcontenttype/>"#,
    r#"<D:getetag/>"#,
    r#"<D:getlastmodified/>"#,
    r#"<D:lockdiscovery/>"#,
    r#"<D:resourcetype/>"#,
    r#"<D:supportedlock/>"#,
    r#"<D:comment/>"#,
    r#"<D:supported-method-set/>"#,
    r#"<D:supported-live-property-set/>"#,
    r#"<D:supported-report-set/>"#,
    r#"<D:supported-query-grammar-set/>"#,
    r#"<D:quota-available-bytes/>"#,
    r#"<D:quota-used-bytes/>"#,
    r#"<D:sync-token/>"#,
    r#"<D:current-user-principal/>"#,
    r#"<D:add-member/>"#,
    r#"<x:color xmlns:x="urn:test"/>"#,
    r#"</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response></D:multistatus>"#,
);
const GOLDEN_INFINITE_QUOTA: &str = concat!(
    r#"<D:multistatus xmlns:D="DAV:"><D:response><D:href>/documents/</D:href>"#,
    r#"<D:propstat>"#,
    r#"<D:prop>"#,
    r#"<D:creationdate/>"#,
    r#"<D:displayname/>"#,
    r#"<D:getcontenttype/>"#,
    r#"<D:getetag/>"#,
    r#"<D:getlastmodified/>"#,
    r#"<D:lockdiscovery/>"#,
    r#"<D:resourcetype/>"#,
    r#"<D:supportedlock/>"#,
    r#"<D:comment/>"#,
    r#"<D:supported-method-set/>"#,
    r#"<D:supported-live-property-set/>"#,
    r#"<D:supported-report-set/>"#,
    r#"<D:supported-query-grammar-set/>"#,
    r#"<D:quota-used-bytes/>"#,
    r#"<D:sync-token/>"#,
    r#"<D:current-user-principal/>"#,
    r#"<D:add-member/>"#,
    r#"<x:color xmlns:x="urn:test"/>"#,
    r#"</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response></D:multistatus>"#,
);
const GOLDEN_CLASS1_FILE: &str = concat!(
    r#"<D:multistatus xmlns:D="DAV:"><D:response><D:href>/documents/</D:href>"#,
    r#"<D:propstat>"#,
    r#"<D:prop>"#,
    r#"<D:creationdate/>"#,
    r#"<D:displayname/>"#,
    r#"<D:getcontenttype/>"#,
    r#"<D:getetag/>"#,
    r#"<D:getlastmodified/>"#,
    r#"<D:lockdiscovery/>"#,
    r#"<D:resourcetype/>"#,
    r#"<D:supportedlock/>"#,
    r#"<x:color xmlns:x="urn:test"/>"#,
    r#"</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response></D:multistatus>"#,
);
const GOLDEN_EXTENSION_VALUES: &str = concat!(
    r#"<D:multistatus xmlns:D="DAV:"><D:response><D:href>/documents/</D:href>"#,
    r#"<D:propstat>"#,
    r#"<D:prop>"#,
    r#"<D:creationdate/>"#,
    r#"<D:displayname/>"#,
    r#"<D:getcontenttype/>"#,
    r#"<D:getetag/>"#,
    r#"<D:getlastmodified/>"#,
    r#"<D:lockdiscovery/>"#,
    r#"<D:resourcetype/>"#,
    r#"<D:supportedlock/>"#,
    r#"<D:owner/>"#,
    r#"<D:comment/>"#,
    r#"<D:supported-method-set/>"#,
    r#"<D:supported-live-property-set/>"#,
    r#"<D:supported-report-set/>"#,
    r#"<D:sync-token/>"#,
    r#"<x:color xmlns:x="urn:test"/>"#,
    r#"</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response></D:multistatus>"#,
);
const GOLDEN_WITHOUT_CLASS1: &str = concat!(
    r#"<D:multistatus xmlns:D="DAV:"><D:response><D:href>/documents/</D:href>"#,
    r#"<D:propstat>"#,
    r#"<D:prop>"#,
    r#"<D:creationdate/>"#,
    r#"<D:displayname/>"#,
    r#"<D:getcontenttype/>"#,
    r#"<D:getetag/>"#,
    r#"<D:getlastmodified/>"#,
    r#"<D:resourcetype/>"#,
    r#"<x:color xmlns:x="urn:test"/>"#,
    r#"</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response></D:multistatus>"#,
);

/// A product can store names through its own API that no XML document can contain. They are left
/// out of `propname` and `allprop`, and the other properties still appear.
#[test]
fn dead_properties_with_names_that_xml_cannot_express_are_left_out() {
    let dead = |name: &str, prefix: Option<&str>, namespace: Option<&str>| DavProp {
        name: name.to_owned(),
        prefix: prefix.map(str::to_owned),
        namespace: namespace.map(str::to_owned),
        xml: Some(b"value".to_vec()),
    };
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    let values = Values {
        dead: vec![
            dead("my prop", None, None),
            dead("1abc", None, Some("urn:test")),
            dead("", None, None),
            dead("a:b", None, None),
            dead("secret", None, Some("not a uri")),
            dead("reserved", None, Some("http://www.w3.org/2000/xmlns/")),
            dead("plain", None, Some("")),
            dead("note", None, Some("http://www.w3.org/XML/1998/namespace")),
            dead("kept", Some("not a prefix"), Some("urn:test")),
        ],
        ..Values::default()
    };
    for request in [
        DavPropfindRequest::PropName,
        DavPropfindRequest::AllProp { include: vec![] },
    ] {
        let item = logs
            .capture(|| {
                build_live_propfind_item(
                    "/documents/".to_owned(),
                    &live_snapshot(),
                    &request,
                    &values,
                    aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default(),
                )
            })
            .expect("PROPFIND item");
        let names = property_names(&item, 200);
        for left_out in ["my prop", "1abc", "", "a:b", "secret", "reserved"] {
            assert!(!names.contains(&left_out), "{request:?}: {left_out:?}");
        }
        for listed in ["displayname", "plain", "note", "kept"] {
            assert!(names.contains(&listed), "{request:?}: {listed:?}");
        }
        assert!(property_multistatus_response(vec![item]).is_ok());
    }
    let logs = logs.text();
    let warnings = logs.lines().filter(|line| line.starts_with("WARN "));
    assert_eq!(warnings.count(), 1, "{logs}");
    assert!(logs.contains("left out"), "{logs}");
    for private in ["my prop", "1abc", "secret", "not a uri"] {
        assert!(!logs.contains(private), "{logs}");
    }
}
