//! Typed live-property values: sync tokens, principals, add-member and quota.

use super::*;

#[test]
fn sync_token_accepts_absolute_uris_and_rejects_missing_or_invalid_values() {
    let snapshot = live_snapshot();
    let urn_token = Values {
        sync_token: Some("urn:uuid:12345678-1234-1234-1234-123456789abc".to_owned()),
        ..Values::default()
    };
    assert!(
        build_live_propfind_item(
            "/documents/".to_owned(),
            &snapshot,
            &DavPropfindRequest::Prop(vec![dav_property("sync-token")]),
            &urn_token,
            aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default()
        )
        .is_ok(),
        "RFC 6578 sync tokens accept absolute non-HTTP URIs"
    );

    let missing = Values {
        sync_token: None,
        ..Values::default()
    };
    assert_eq!(
        build_live_propfind_item(
            "/documents/".to_owned(),
            &snapshot,
            &DavPropfindRequest::Prop(vec![dav_property("sync-token")]),
            &missing,
            aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default()
        ),
        Err(DavLivePropertyError::MissingRequiredValue {
            property: DavLiveProperty::SyncToken,
        })
    );

    let invalid = Values {
        sync_token: Some("bad token".to_owned()),
        ..Values::default()
    };
    assert_eq!(
        build_live_propfind_item(
            "/documents/".to_owned(),
            &snapshot,
            &DavPropfindRequest::Prop(vec![dav_property("sync-token")]),
            &invalid,
            aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default()
        ),
        Err(DavLivePropertyError::InvalidRepresentation {
            property: DavLiveProperty::SyncToken,
        })
    );
}

#[test]
fn current_principal_rejects_missing_or_invalid_urls() {
    let snapshot = live_snapshot();
    for value in [
        "/principals/users/alice",
        "https:principal.example/alice",
        " https://principal.example/alice",
    ] {
        let invalid_principal = Values {
            current_principal: Some(value.to_owned()),
            ..Values::default()
        };
        assert_eq!(
            build_live_propfind_item(
                "/documents/".to_owned(),
                &snapshot,
                &DavPropfindRequest::Prop(vec![dav_property("current-user-principal")]),
                &invalid_principal,
                aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default()
            ),
            Err(DavLivePropertyError::InvalidRepresentation {
                property: DavLiveProperty::CurrentUserPrincipal,
            }),
            "invalid RFC 5397 principal URL: {value}"
        );
    }

    let missing_principal = Values {
        current_principal: None,
        ..Values::default()
    };
    assert_eq!(
        build_live_propfind_item(
            "/documents/".to_owned(),
            &snapshot,
            &DavPropfindRequest::Prop(vec![dav_property("current-user-principal")]),
            &missing_principal,
            aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default()
        ),
        Err(DavLivePropertyError::MissingRequiredValue {
            property: DavLiveProperty::CurrentUserPrincipal,
        })
    );
}

#[test]
fn add_member_accepts_supported_uri_shapes_and_rejects_missing_or_invalid_values() {
    let snapshot = live_snapshot();
    for value in ["urn:example:add-member", "//other.example/post"] {
        let invalid_add_member = Values {
            add_member: Some(value.to_owned()),
            ..Values::default()
        };
        assert_eq!(
            build_live_propfind_item(
                "/documents/".to_owned(),
                &snapshot,
                &DavPropfindRequest::Prop(vec![dav_property("add-member")]),
                &invalid_add_member,
                aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default()
            ),
            Err(DavLivePropertyError::InvalidRepresentation {
                property: DavLiveProperty::AddMember,
            }),
            "invalid Add-Member URI: {value}"
        );
    }

    let missing_add_member = Values {
        add_member: None,
        ..Values::default()
    };
    assert_eq!(
        build_live_propfind_item(
            "/documents/".to_owned(),
            &snapshot,
            &DavPropfindRequest::Prop(vec![dav_property("add-member")]),
            &missing_add_member,
            aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default()
        ),
        Err(DavLivePropertyError::MissingRequiredValue {
            property: DavLiveProperty::AddMember,
        })
    );

    let absolute_add_member = Values {
        add_member: Some("https://dav.example/documents;add-member/".to_owned()),
        ..Values::default()
    };
    build_live_propfind_item(
        "/documents/".to_owned(),
        &snapshot,
        &DavPropfindRequest::Prop(vec![dav_property("add-member")]),
        &absolute_add_member,
        aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default(),
    )
    .expect("absolute HTTP(S) Add-Member URI shape");
}

#[test]
fn quota_used_bytes_requires_a_snapshot_for_supported_collections() {
    let snapshot = live_snapshot();
    let quota = Values {
        quota: None,
        ..Values::default()
    };
    assert_eq!(
        build_live_propfind_item(
            "/documents/".to_owned(),
            &snapshot,
            &DavPropfindRequest::Prop(vec![dav_property("quota-used-bytes")]),
            &quota,
            aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default()
        ),
        Err(DavLivePropertyError::MissingRequiredValue {
            property: DavLiveProperty::QuotaUsedBytes,
        })
    );
}

#[test]
fn current_principal_and_add_member_render_typed_href_values() {
    let snapshot = live_snapshot();
    let values = Values {
        unauthenticated: true,
        ..Values::default()
    };
    let item = build_live_propfind_item(
        "/documents/".to_owned(),
        &snapshot,
        &DavPropfindRequest::Prop(vec![
            dav_property("current-user-principal"),
            dav_property("add-member"),
        ]),
        &values,
        aster_forge_webdav::methods::property::DavPropertyMaterializationLimits::default(),
    )
    .expect("principal and add-member");
    let principal = String::from_utf8(
        property_element(&item, 200, "current-user-principal")
            .to_bytes()
            .expect("principal XML"),
    )
    .expect("UTF-8 principal XML");
    assert!(principal.contains("unauthenticated"), "{principal}");
    let add_member = String::from_utf8(
        property_element(&item, 200, "add-member")
            .to_bytes()
            .expect("add-member XML"),
    )
    .expect("UTF-8 add-member XML");
    assert!(
        add_member.contains("/documents;add-member/"),
        "{add_member}"
    );
}
