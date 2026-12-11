//! RFC 4331: the two quota live properties, `DAV:quota-available-bytes` and
//! `DAV:quota-used-bytes`, come from the product's `DavLivePropertyValueSnapshot::quota`.

use super::*;

fn item(
    request: &DavPropfindRequest,
    values: &Values,
) -> aster_forge_webdav::wire::xml::response::DavMultiStatusItem {
    build_live_propfind_item(
        "/documents/".to_owned(),
        &live_snapshot(),
        request,
        values,
        aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default(),
    )
    .expect("PROPFIND item")
}

const QUOTA_NAMES: [&str; 2] = ["quota-available-bytes", "quota-used-bytes"];

/// [RFC 4331 §2](https://www.rfc-editor.org/rfc/rfc4331#section-2): "A `<DAV:allprop>` PROPFIND
/// request SHOULD NOT return any of the properties defined by this document."
#[test]
fn rfc4331_2_allprop_returns_no_quota_property() {
    let item = item(
        &DavPropfindRequest::AllProp {
            include: Vec::new(),
        },
        &Values::default(),
    );
    let names = property_names(&item, 200);
    for quota in QUOTA_NAMES {
        assert!(!names.contains(&quota), "{quota} in allprop: {names:?}");
    }
}

/// RFC 4331 §2: the names "MUST be returned in a `<DAV:propname>` request for a resource that
/// supports the properties, except in the case of infinite limits"; §3: with no quota enforced
/// "the server MAY choose not to return" `quota-available-bytes`.
#[test]
fn rfc4331_2_propname_lists_both_names_unless_the_limit_is_infinite() {
    let limited = item(&DavPropfindRequest::PropName, &Values::default());
    let names = property_names(&limited, 200);
    for quota in QUOTA_NAMES {
        assert!(names.contains(&quota), "{quota} missing: {names:?}");
    }

    let infinite = item(
        &DavPropfindRequest::PropName,
        &Values {
            quota: Some(DavQuotaSnapshot {
                used_bytes: 400,
                available_bytes: None,
            }),
            ..Values::default()
        },
    );
    let names = property_names(&infinite, 200);
    assert!(names.contains(&"quota-used-bytes"), "{names:?}");
    assert!(!names.contains(&"quota-available-bytes"), "{names:?}");
}

/// [RFC 4331 §3](https://www.rfc-editor.org/rfc/rfc4331#section-3) and
/// [§4](https://www.rfc-editor.org/rfc/rfc4331#section-4): each value is "the value in octets".
#[test]
fn rfc4331_3_4_values_are_octets() {
    let item = item(
        &DavPropfindRequest::Prop(vec![
            dav_property("quota-available-bytes"),
            dav_property("quota-used-bytes"),
        ]),
        &Values::default(),
    );
    for (name, octets) in [
        ("quota-available-bytes", "600"),
        ("quota-used-bytes", "400"),
    ] {
        let xml = String::from_utf8(
            property_element(&item, 200, name)
                .to_bytes()
                .expect("property XML"),
        )
        .expect("UTF-8");
        assert!(xml.contains(&format!(">{octets}<")), "{name}: {xml}");
    }
}

/// RFC 4331 §3 and §4: "The value of this property is protected", and "a 403 Forbidden response
/// is RECOMMENDED for attempts to write" it, and "the server SHOULD include an XML error body ...
/// with the `<DAV:cannot-modify-protected-property/>` precondition tag". The atomic PROPPATCH
/// plan refuses the whole request: the quota property is protected (403 with the precondition),
/// the property beside it fails with a bare 424.
#[test]
fn rfc4331_3_4_quota_properties_are_protected() {
    let snapshot = live_snapshot();
    for quota in QUOTA_NAMES {
        let protected = live_property_protection(&snapshot, &dav_property(quota));
        assert_eq!(protected, DavPropertyProtection::Protected, "{quota}");
        let plan = plan_atomic_proppatch([protected, DavPropertyProtection::Writable]);
        assert!(!plan.apply, "{quota}");
        assert_eq!(
            plan.outcomes,
            [
                DavProppatchOutcome::Protected,
                DavProppatchOutcome::Status(StatusCode::FAILED_DEPENDENCY)
            ],
            "{quota}"
        );
        let item = build_proppatch_item(
            "/documents/".to_owned(),
            plan.outcomes.into_iter().zip([
                dav_property_name_element(&dav_property(quota)),
                dav_property_name_element(&property("color", Some("urn:test"), Some("x"))),
            ]),
        );
        let xml = super::proppatch::multistatus_xml(item);
        let propstats = super::proppatch::propstats(&xml);
        assert_eq!(propstats.len(), 2, "{xml}");
        let forbidden = propstats
            .iter()
            .find(|propstat| propstat.contains("403 Forbidden"))
            .expect("the 403 propstat");
        assert!(forbidden.contains(&format!("<D:{quota}/>")), "{xml}");
        assert!(
            forbidden.contains("<D:error><D:cannot-modify-protected-property/></D:error>"),
            "{quota}: {xml}"
        );
        let dependency = propstats
            .iter()
            .find(|propstat| propstat.contains("424 Failed Dependency"))
            .expect("the 424 propstat");
        assert!(!dependency.contains("<D:error"), "{quota}: {xml}");
    }
}
