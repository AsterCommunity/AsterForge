//! VERSION-CONTROL planning, execution and checked-in/out mutation policy.

use super::*;

#[test]
fn version_control_plans_versionable_and_already_controlled_targets() {
    let versionable = versioning_snapshot(
        DavResourceState::File,
        DavVersioningState::Versionable,
        &[DavMethod::Options, DavMethod::VersionControl],
    );
    assert_eq!(
        plan_version_control_request(&versionable, b"")
            .expect("versionable plan")
            .action,
        DavVersionControlAction::PutUnderVersionControl
    );
    let controlled = versioning_snapshot(
        DavResourceState::File,
        DavVersioningState::CheckedOut,
        &[DavMethod::Options, DavMethod::VersionControl],
    );
    assert_eq!(
        plan_version_control_request(
            &controlled,
            br#"<D:version-control xmlns:D="DAV:"><X:future xmlns:X="urn:x"/></D:version-control>"#,
        )
        .expect("already controlled plan")
        .action,
        DavVersionControlAction::AlreadyControlled
    );
    assert_eq!(
        plan_version_control_request(&controlled, br#"<X:version-control xmlns:X="urn:x"/>"#),
        Err(DavVersionControlPlanError::Xml(DavXmlError::InvalidGrammar))
    );
    assert_eq!(
        plan_version_control_request(
            &controlled,
            br#"<!DOCTYPE x [<!ENTITY e SYSTEM "file:///TARGET">]><D:version-control xmlns:D="DAV:">&e;</D:version-control>"#,
        ),
        Err(DavVersionControlPlanError::Xml(DavXmlError::ExternalEntity))
    );

    let checked_in = versioning_snapshot(
        DavResourceState::File,
        DavVersioningState::CheckedIn,
        &[DavMethod::Options, DavMethod::VersionControl],
    );
    assert_eq!(
        plan_version_control_request(&checked_in, b"")
            .expect("checked-in plan")
            .action,
        DavVersionControlAction::AlreadyControlled
    );

    let immutable = versioning_snapshot(
        DavResourceState::File,
        DavVersioningState::Version,
        &[DavMethod::Options],
    );
    assert_eq!(
        plan_version_control_request(&immutable, b""),
        Err(DavVersionControlPlanError::MethodNotAllowed)
    );

    let unsupported = plan_capabilities::<Unlimited>(DavCapabilityDeclaration::new(
        DavResourceState::File,
        DavMethodSet::from_methods(&[DavMethod::Options]),
    ))
    .expect("unsupported snapshot");
    assert_eq!(
        plan_version_control_request(&unsupported, b""),
        Err(DavVersionControlPlanError::MethodNotAllowed)
    );
}

#[test]
fn version_control_response_is_empty_without_extensions_and_structured_with_them() {
    let empty = version_control_response(DavVersionControlResult {
        response_extensions: Vec::new(),
    })
    .expect("empty success");
    assert_eq!(empty.status, StatusCode::OK);
    assert!(matches!(empty.body, DavResponseBody::Empty));

    let mut extension = DavXmlElement::new("X:created-version");
    extension.namespace = Some("urn:test".to_owned());
    extension
        .namespaces
        .insert("X".to_owned(), "urn:test".to_owned());
    extension
        .children
        .push(DavXmlNode::Text("/versions/1".to_owned()));
    let response = version_control_response(DavVersionControlResult {
        response_extensions: vec![extension],
    })
    .expect("extension success");
    let xml = body_text(&response);
    assert!(xml.contains("version-control-response"), "{xml}");
    assert!(xml.contains("created-version"), "{xml}");
}

#[derive(Debug)]
struct RecordingVersionControlPort {
    seen: Mutex<Vec<DavVersionControlPlan>>,
    result: Result<DavVersionControlResult, DavWriteError>,
}

impl DavVersionControlPort for RecordingVersionControlPort {
    fn version_control(
        &self,
        plan: DavVersionControlPlan,
    ) -> impl Future<Output = Result<DavVersionControlResult, DavWriteError>> + Send {
        std::future::ready({
            self.seen.lock().expect("recording lock").push(plan);
            self.result.clone()
        })
    }
}

#[test]
fn version_control_executor_passes_the_plan_once_and_preserves_its_error() {
    let plan = DavVersionControlPlan {
        action: DavVersionControlAction::PutUnderVersionControl,
    };
    let port = RecordingVersionControlPort {
        seen: Mutex::new(Vec::new()),
        result: Ok(DavVersionControlResult {
            response_extensions: Vec::new(),
        }),
    };
    let result = block_on(execute_version_control(&port, plan)).expect("transaction result");
    assert_eq!(
        result.response_extensions,
        [] as [aster_forge_webdav::wire::xml::DavXmlElement; 0]
    );
    assert_eq!(*port.seen.lock().expect("recorded plan"), vec![plan]);

    for error in [
        DavWriteError::from(DavBackendError::new(DavBackendErrorKind::Conflict)),
        DavLockRefusal::TokenNotSubmitted {
            lock_root: DavPath::new("/locked/").expect("lock root"),
            checked: Some(DavPath::new("/locked/").expect("checked resource")),
        }
        .into(),
    ] {
        let failing = RecordingVersionControlPort {
            seen: Mutex::new(Vec::new()),
            result: Err(error.clone()),
        };
        assert_eq!(
            block_on(execute_version_control(&failing, plan)),
            Err(error)
        );
        assert_eq!(*failing.seen.lock().expect("recorded plan"), vec![plan]);
    }
}

#[test]
fn checked_in_mutations_cover_every_auto_version_mode_and_lock_state() {
    let methods = [
        DavMethod::Options,
        DavMethod::Put,
        DavMethod::Proppatch,
        DavMethod::Delete,
        DavMethod::Copy,
        DavMethod::Move,
        DavMethod::Lock,
        DavMethod::Unlock,
        DavMethod::Report,
    ];
    let checked_in = versioning_snapshot(
        DavResourceState::File,
        DavVersioningState::CheckedIn,
        &methods,
    );
    assert_eq!(
        plan_versioning_method(&checked_in, DavMethod::Put),
        Err(DavVersioningPrecondition::CannotModifyVersionControlledContent)
    );
    assert_eq!(
        plan_versioning_method(&checked_in, DavMethod::Proppatch),
        Err(DavVersioningPrecondition::CannotModifyVersionControlledProperty)
    );

    let mut declaration = checked_in.declaration().clone();
    declaration.versioning.auto_version = DavAutoVersion::CheckoutCheckin;
    let auto = plan_capabilities::<Unlimited>(declaration).expect("auto-version snapshot");
    assert_eq!(
        plan_versioning_method(&auto, DavMethod::Put),
        Ok(DavVersioningMethodPlan::AutoCheckoutCheckin)
    );

    for (auto_version, write_locked, expected) in [
        (
            DavAutoVersion::CheckoutUnlockedCheckin,
            false,
            DavVersioningMethodPlan::AutoCheckoutCheckin,
        ),
        (
            DavAutoVersion::CheckoutUnlockedCheckin,
            true,
            DavVersioningMethodPlan::AutoCheckout,
        ),
        (
            DavAutoVersion::Checkout,
            false,
            DavVersioningMethodPlan::AutoCheckout,
        ),
        (
            DavAutoVersion::LockedCheckout,
            true,
            DavVersioningMethodPlan::AutoCheckout,
        ),
    ] {
        let mut declaration = checked_in.declaration().clone();
        declaration.versioning.auto_version = auto_version;
        declaration.versioning.write_locked = write_locked;
        let snapshot = plan_capabilities::<Unlimited>(declaration).expect("auto-version snapshot");
        assert_eq!(
            plan_versioning_method(&snapshot, DavMethod::Put),
            Ok(expected)
        );
    }

    let mut locked_checkout = checked_in.declaration().clone();
    locked_checkout.versioning.auto_version = DavAutoVersion::LockedCheckout;
    let locked_checkout =
        plan_capabilities::<Unlimited>(locked_checkout).expect("unlocked target snapshot");
    assert_eq!(
        plan_versioning_method(&locked_checkout, DavMethod::Put),
        Err(DavVersioningPrecondition::CannotModifyVersionControlledContent)
    );
    assert_eq!(
        plan_versioning_method(&locked_checkout, DavMethod::Proppatch),
        Err(DavVersioningPrecondition::CannotModifyVersionControlledProperty)
    );
}

#[test]
fn checked_out_mutations_and_unlock_use_explicit_automatic_checkout_lock_facts() {
    let methods = [
        DavMethod::Options,
        DavMethod::Put,
        DavMethod::Lock,
        DavMethod::Unlock,
    ];
    let checked_out = versioning_snapshot(
        DavResourceState::File,
        DavVersioningState::CheckedOut,
        &methods,
    );
    assert_eq!(
        plan_versioning_method(&checked_out, DavMethod::Put),
        Ok(DavVersioningMethodPlan::DirectMutation)
    );
    let mut auto_checkout_lock = checked_out.declaration().clone();
    auto_checkout_lock.versioning.auto_version = DavAutoVersion::CheckoutUnlockedCheckin;
    auto_checkout_lock.versioning.write_locked = true;
    auto_checkout_lock.versioning.auto_checkout_lock = true;
    let auto_checkout_lock = plan_capabilities::<Unlimited>(auto_checkout_lock)
        .expect("automatic checkout lock snapshot");
    assert_eq!(
        plan_versioning_method(&auto_checkout_lock, DavMethod::Unlock),
        Ok(DavVersioningMethodPlan::AutoCheckinOnUnlock)
    );
}

#[test]
fn immutable_version_mutations_cover_modify_rename_copy_and_delete_policy() {
    let methods = [
        DavMethod::Options,
        DavMethod::Put,
        DavMethod::Proppatch,
        DavMethod::Delete,
        DavMethod::Copy,
        DavMethod::Move,
        DavMethod::Report,
    ];
    let version = versioning_snapshot(
        DavResourceState::File,
        DavVersioningState::Version,
        &methods,
    );
    assert_eq!(
        plan_versioning_method(&version, DavMethod::Put),
        Err(DavVersioningPrecondition::CannotModifyVersion)
    );
    assert_eq!(
        plan_versioning_method(&version, DavMethod::Proppatch),
        Err(DavVersioningPrecondition::CannotModifyVersion)
    );
    assert_eq!(
        plan_versioning_method(&version, DavMethod::Move),
        Err(DavVersioningPrecondition::CannotRenameVersion)
    );
    assert_eq!(
        plan_versioning_method(&version, DavMethod::Delete),
        Err(DavVersioningPrecondition::NoVersionDelete)
    );
    assert_eq!(
        plan_versioning_method(&version, DavMethod::Copy),
        Ok(DavVersioningMethodPlan::DirectMutation)
    );
    let mut delete_allowed = version.declaration().clone();
    delete_allowed.versioning.allow_version_delete = true;
    let delete_allowed =
        plan_capabilities::<Unlimited>(delete_allowed).expect("version DELETE snapshot");
    assert_eq!(
        plan_versioning_method(&delete_allowed, DavMethod::Delete),
        Ok(DavVersioningMethodPlan::DeleteVersion)
    );
}

#[test]
fn version_control_target_kinds_and_precondition_responses_are_typed() {
    for resource in [DavResourceState::Collection, DavResourceState::Unmapped] {
        let snapshot = versioning_snapshot(
            resource,
            DavVersioningState::Versionable,
            &[DavMethod::Options, DavMethod::VersionControl],
        );
        assert_eq!(
            plan_versioning_method(&snapshot, DavMethod::VersionControl),
            Ok(DavVersioningMethodPlan::VersionControl(
                DavVersionControlAction::PutUnderVersionControl
            ))
        );
    }

    let response_snapshot = versioning_snapshot(
        DavResourceState::File,
        DavVersioningState::Version,
        &[
            DavMethod::Options,
            DavMethod::Put,
            DavMethod::Proppatch,
            DavMethod::Delete,
            DavMethod::Move,
        ],
    );
    for error in [
        DavVersioningPrecondition::CannotModifyVersionControlledContent,
        DavVersioningPrecondition::CannotModifyVersionControlledProperty,
        DavVersioningPrecondition::CannotModifyVersion,
        DavVersioningPrecondition::CannotRenameVersion,
        DavVersioningPrecondition::NoVersionDelete,
    ] {
        let response = versioning_precondition_response(&response_snapshot, error)
            .expect("DAV error response");
        assert_eq!(response.status, StatusCode::FORBIDDEN);
        assert!(body_text(&response).contains("D:error"));
    }
}

#[test]
fn version_control_plan_errors_render_protocol_status_and_condition() {
    let snapshot = versioning_snapshot(
        DavResourceState::File,
        DavVersioningState::Versionable,
        &[DavMethod::Options, DavMethod::VersionControl],
    );
    let response = version_control_plan_error_response(
        &snapshot,
        DavVersionControlPlanError::Xml(DavXmlError::ExternalEntity),
    )
    .expect("external entity response");
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    assert!(body_text(&response).contains("no-external-entities"));

    let response = versioning_precondition_response(
        &snapshot,
        DavVersioningPrecondition::CannotModifyVersionControlledContent,
    )
    .expect("precondition response");
    assert!(body_text(&response).contains("cannot-modify-version-controlled-content"));

    let disallowed = versioning_snapshot(
        DavResourceState::File,
        DavVersioningState::Versionable,
        &[DavMethod::Options],
    );
    let response = version_control_plan_error_response(
        &disallowed,
        DavVersionControlPlanError::MethodNotAllowed,
    )
    .expect("405 response");
    assert_eq!(response.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers.get("Allow").expect("Allow"), "OPTIONS");
    let response =
        versioning_precondition_response(&disallowed, DavVersioningPrecondition::MethodNotAllowed)
            .expect("versioning 405 response");
    assert_eq!(response.headers.get("Allow").expect("Allow"), "OPTIONS");
}
