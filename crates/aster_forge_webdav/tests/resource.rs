//! Contract tests for resource identity, descendant rules, and path boundaries.

use aster_forge_webdav::{
    DavCopyMoveMethod, DavMutationFailure, DavMutationPlanError, DavOverwrite, DavPath,
    DavResourceKind, DavResponseBody, DavTreeDepth, Depth, collection_created_response,
    delete_success_response, is_descendant_path, mutation_multistatus_response,
    mutation_plan_error_response, mutation_success_response, plan_copy_move_request,
    replace_relative_prefix, resource_identity_path, same_resource_path,
    validate_collection_create_target, validate_delete_target,
};
use http::StatusCode;

#[test]
fn resource_identity_and_descendant_rules_use_path_boundaries() {
    assert_eq!(resource_identity_path("/"), "/");
    assert_eq!(resource_identity_path("/docs///"), "/docs");
    assert!(same_resource_path("/docs", "/docs/"));
    assert!(!same_resource_path("/docs", "/docs-2"));
    assert!(is_descendant_path("/docs/", "/docs/sub/file.txt"));
    assert!(!is_descendant_path("/docs", "/docs-2/file.txt"));
    assert!(!is_descendant_path("/docs", "/docs"));
    assert!(!is_descendant_path("/", "/docs"));
}

#[test]
fn recursive_mutation_path_rebasing_respects_segment_and_collection_boundaries() {
    assert_eq!(
        replace_relative_prefix("/docs/docs/file.txt", "/docs", "/archive"),
        "/archive/docs/file.txt"
    );
    assert_eq!(
        replace_relative_prefix("/docs/", "/docs/", "/archive/"),
        "/archive/"
    );
    assert_eq!(
        replace_relative_prefix("/docs/sub/", "/docs/", "/archive/"),
        "/archive/sub/"
    );
    assert_eq!(
        replace_relative_prefix("/docs2/file.txt", "/docs", "/archive"),
        "/archive/docs2/file.txt"
    );
}

#[test]
fn mutation_success_selects_created_or_no_content_with_no_store() {
    let created = mutation_success_response(false);
    assert_eq!(created.status, StatusCode::CREATED);
    assert_eq!(created.headers.get("Cache-Control").unwrap(), "no-store");

    let replaced = mutation_success_response(true);
    assert_eq!(replaced.status, StatusCode::NO_CONTENT);
    assert_eq!(replaced.headers.get("Cache-Control").unwrap(), "no-store");
}

#[test]
fn partial_failures_compose_locked_dav_error_and_plain_status_items() {
    let response = mutation_multistatus_response(
        "/webdav",
        &[
            DavMutationFailure::locked(
                DavPath::new("/locked.txt").expect("path"),
                DavPath::new("/parent/").expect("lock path"),
            ),
            DavMutationFailure::status(
                DavPath::new("/missing.txt").expect("path"),
                StatusCode::NOT_FOUND.as_u16(),
            ),
            // Without a lock root there is no token to ask for.
            DavMutationFailure::status(
                DavPath::new("/unusable.txt").expect("path"),
                StatusCode::LOCKED.as_u16(),
            ),
        ],
    )
    .expect("multistatus response");
    assert_eq!(response.status, StatusCode::MULTI_STATUS);
    assert_eq!(response.headers.get("Cache-Control").unwrap(), "no-store");
    let DavResponseBody::Bytes(body) = response.body else {
        panic!("multistatus should have an XML body");
    };
    let xml = String::from_utf8(body.to_vec()).expect("UTF-8 XML");
    assert_eq!(xml.matches("<D:lock-token-submitted>").count(), 1, "{xml}");
    assert!(xml.contains("/webdav/parent/"), "{xml}");
    assert!(xml.contains("HTTP/1.1 404 Not Found"), "{xml}");
}

/// RFC 4918 §9.8.4 and §9.9.3: replacing a destination that contains the source would delete the
/// source first, so it is 403 for every kind, depth and `Overwrite`.
#[test]
fn rfc4918_9_9_3_planner_refuses_a_destination_containing_the_source() {
    for method in [DavCopyMoveMethod::Copy, DavCopyMoveMethod::Move] {
        for (source_kind, depth) in [
            (DavResourceKind::File, Depth::Infinity),
            (DavResourceKind::Collection, Depth::Infinity),
            (DavResourceKind::Collection, Depth::Zero),
        ] {
            for overwrite in [DavOverwrite::Forbidden, DavOverwrite::Allowed] {
                for destination in ["/a", "/a/", "/a/b/", "/"] {
                    assert_eq!(
                        plan_copy_move_request(
                            method,
                            depth,
                            source_kind,
                            Some(DavResourceKind::Collection),
                            "/a/b/x",
                            destination,
                            overwrite,
                        ),
                        Err(DavMutationPlanError::Forbidden),
                        "{method:?} to {destination}"
                    );
                }
            }
        }
        // A sibling whose name starts like an ancestor's contains nothing.
        plan_copy_move_request(
            method,
            Depth::Infinity,
            DavResourceKind::File,
            Some(DavResourceKind::Collection),
            "/ab/x",
            "/a",
            DavOverwrite::Allowed,
        )
        .expect("an unrelated destination");
    }
}

#[test]
fn resource_shape_planner_enforces_depth_path_and_overwrite_rules() {
    assert_eq!(
        validate_delete_target(DavResourceKind::Collection, Depth::Zero),
        Err(DavMutationPlanError::BadRequest)
    );
    validate_delete_target(DavResourceKind::File, Depth::Zero).expect("file DELETE ignores Depth");

    let cases = [
        (
            DavCopyMoveMethod::Move,
            Depth::Zero,
            "/docs",
            "/archive",
            DavOverwrite::Allowed,
            DavMutationPlanError::BadRequest,
        ),
        (
            DavCopyMoveMethod::Copy,
            Depth::One,
            "/docs",
            "/archive",
            DavOverwrite::Allowed,
            DavMutationPlanError::BadRequest,
        ),
        (
            DavCopyMoveMethod::Copy,
            Depth::Infinity,
            "/docs",
            "/docs/sub",
            DavOverwrite::Allowed,
            DavMutationPlanError::Forbidden,
        ),
        (
            DavCopyMoveMethod::Copy,
            Depth::Infinity,
            "/docs",
            "/archive",
            DavOverwrite::Forbidden,
            DavMutationPlanError::PreconditionFailed,
        ),
    ];
    for (method, depth, source, destination, overwrite, expected) in cases {
        assert_eq!(
            plan_copy_move_request(
                method,
                depth,
                DavResourceKind::Collection,
                Some(DavResourceKind::Collection),
                source,
                destination,
                overwrite,
            ),
            Err(expected)
        );
        assert_eq!(
            mutation_plan_error_response(expected)
                .headers
                .get("Cache-Control")
                .unwrap(),
            "no-store"
        );
    }
}

/// RFC 4918 §9.8.3 and §9.9.2: what the plan transfers, and how deep the destination's locks are
/// checked, for every method, depth and kind of source and destination.
#[test]
fn rfc4918_9_8_3_copy_and_move_plan_their_depths() {
    use DavCopyMoveMethod::{Copy, Move};
    use DavResourceKind::{Collection, File};
    use DavTreeDepth::{Infinity, Zero};
    for (method, depth, source, destination, expected) in [
        (
            Copy,
            Depth::Infinity,
            Collection,
            None,
            (Infinity, Infinity),
        ),
        (
            Copy,
            Depth::Infinity,
            Collection,
            Some(Collection),
            (Infinity, Infinity),
        ),
        (
            Copy,
            Depth::Infinity,
            Collection,
            Some(File),
            (Infinity, Infinity),
        ),
        (Copy, Depth::Zero, Collection, None, (Zero, Zero)),
        (Copy, Depth::Zero, Collection, Some(File), (Zero, Zero)),
        (
            Copy,
            Depth::Zero,
            Collection,
            Some(Collection),
            (Zero, Infinity),
        ),
        (Copy, Depth::Infinity, File, None, (Zero, Zero)),
        (Copy, Depth::Zero, File, Some(File), (Zero, Zero)),
        (
            Copy,
            Depth::Infinity,
            File,
            Some(Collection),
            (Zero, Infinity),
        ),
        (
            Move,
            Depth::Infinity,
            Collection,
            None,
            (Infinity, Infinity),
        ),
        (
            Move,
            Depth::Infinity,
            Collection,
            Some(File),
            (Infinity, Infinity),
        ),
        (
            Move,
            Depth::Infinity,
            Collection,
            Some(Collection),
            (Infinity, Infinity),
        ),
        (Move, Depth::Infinity, File, None, (Zero, Zero)),
        (Move, Depth::Zero, File, Some(File), (Zero, Zero)),
        (
            Move,
            Depth::Infinity,
            File,
            Some(Collection),
            (Zero, Infinity),
        ),
    ] {
        let plan = plan_copy_move_request(
            method,
            depth,
            source,
            destination,
            "/docs",
            "/archive",
            DavOverwrite::Allowed,
        )
        .expect("valid plan");
        assert_eq!(
            (plan.depth, plan.destination_depth),
            expected,
            "{method:?} {depth:?} {source:?} onto {destination:?}"
        );
    }
}

#[test]
fn mkcol_and_delete_success_responses_are_protocol_owned() {
    assert_eq!(
        validate_collection_create_target("/"),
        Err(DavMutationPlanError::MethodNotAllowed)
    );
    validate_collection_create_target("/space folder/").expect("non-root MKCOL target");
    assert_eq!(
        mutation_plan_error_response(DavMutationPlanError::Conflict).status,
        StatusCode::CONFLICT
    );
    let path = DavPath::new("/space folder/").expect("path");
    let created = collection_created_response("/webdav", &path).expect("MKCOL response");
    assert_eq!(created.status, StatusCode::CREATED);
    assert_eq!(
        created.headers.get("Content-Location").unwrap(),
        "/webdav/space%20folder/"
    );
    assert_eq!(delete_success_response().status, StatusCode::NO_CONTENT);
}
