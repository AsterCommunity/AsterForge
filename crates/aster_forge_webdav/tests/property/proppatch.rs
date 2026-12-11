//! PROPPATCH `propstat` preconditions: only a property refused because it is protected carries
//! `DAV:cannot-modify-protected-property`
//! ([RFC 4918 §16](https://www.rfc-editor.org/rfc/rfc4918#section-16)), inside its `propstat`
//! after the status ([§14.22](https://www.rfc-editor.org/rfc/rfc4918#section-14.22)).

use super::*;

/// The 207 body of `item`.
pub(super) fn multistatus_xml(
    item: aster_forge_webdav::wire::xml::response::DavMultiStatusItem,
) -> String {
    let response = property_multistatus_response(vec![item]).expect("multistatus");
    assert_eq!(response.status, StatusCode::MULTI_STATUS);
    let DavResponseBody::Bytes(body) = response.body else {
        panic!("a PROPPATCH answers a buffered 207");
    };
    String::from_utf8(body.to_vec()).expect("UTF-8")
}

/// Each `<D:propstat>` of `xml`, in document order.
pub(super) fn propstats(xml: &str) -> Vec<&str> {
    xml.split("<D:propstat>")
        .skip(1)
        .map(|rest| rest.split("</D:propstat>").next().expect("closed propstat"))
        .collect()
}

fn color() -> DavXmlElement {
    dav_property_name_element(&property("color", Some("urn:test"), Some("x")))
}

/// RFC 4918 §9.2.1: "403 (Forbidden): The client has attempted to set a protected property, such
/// as DAV:getetag. If returning this error, the server SHOULD use the precondition code
/// 'cannot-modify-protected-property' inside the response body." §14.22 puts it in the
/// `propstat`: `(prop, status, error?, responsedescription?)`.
#[test]
fn rfc4918_16_a_protected_property_is_403_with_cannot_modify_protected_property() {
    let snapshot = live_snapshot();
    let getetag = dav_property("getetag");
    let plan = plan_atomic_proppatch([
        live_property_protection(&snapshot, &getetag),
        DavPropertyProtection::Writable,
    ]);
    assert!(!plan.apply);
    let item = build_proppatch_item(
        "/documents/".to_owned(),
        plan.outcomes
            .into_iter()
            .zip([dav_property_name_element(&getetag), color()]),
    );
    let xml = multistatus_xml(item);
    let propstats = propstats(&xml);
    assert_eq!(propstats.len(), 2, "{xml}");

    let protected = propstats
        .iter()
        .find(|propstat| propstat.contains("<D:getetag/>"))
        .expect("the getetag propstat");
    let status = protected
        .find("<D:status>HTTP/1.1 403 Forbidden</D:status>")
        .expect("403");
    let error = protected
        .find("<D:error><D:cannot-modify-protected-property/></D:error>")
        .expect("the precondition");
    assert!(status < error, "the error follows the status: {xml}");
    assert!(protected.ends_with("</D:error>"), "{xml}");

    let dependent = propstats
        .iter()
        .find(|propstat| propstat.contains("<x:color"))
        .expect("the color propstat");
    assert!(dependent.contains("424 Failed Dependency"), "{xml}");
    assert!(!dependent.contains("<D:error"), "{xml}");
    assert!(!xml.contains("<D:error></D:error>"), "{xml}");
}

/// RFC 4918 §9.2.1 also has a bare 403: "The client, for reasons the server chooses not to
/// specify, cannot alter one of the properties." A product's own refusal stays bare, even beside
/// a protected property's 403: the two are separate `propstat` groups.
#[test]
fn rfc4918_16_a_403_for_another_reason_carries_no_precondition() {
    let bare = multistatus_xml(build_proppatch_item(
        "/documents/".to_owned(),
        [(DavProppatchOutcome::Status(StatusCode::FORBIDDEN), color())],
    ));
    assert!(bare.contains("403 Forbidden"), "{bare}");
    assert!(!bare.contains("<D:error"), "{bare}");

    let mixed = multistatus_xml(build_proppatch_item(
        "/documents/".to_owned(),
        [
            (DavProppatchOutcome::Status(StatusCode::FORBIDDEN), color()),
            (
                DavProppatchOutcome::Protected,
                dav_property_name_element(&dav_property("getetag")),
            ),
        ],
    ));
    let propstats = propstats(&mixed);
    assert_eq!(propstats.len(), 2, "{mixed}");
    for propstat in &propstats {
        assert!(propstat.contains("403 Forbidden"), "{mixed}");
        assert_eq!(
            propstat.contains("cannot-modify-protected-property"),
            propstat.contains("<D:getetag/>"),
            "only the protected property's propstat names the precondition: {mixed}"
        );
    }
}
