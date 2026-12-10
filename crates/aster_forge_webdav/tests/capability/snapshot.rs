//! One capability snapshot behind OPTIONS, 405 responses, dispatch and `DeltaV` discovery.

use super::*;

#[test]
fn options_405_and_dispatch_observe_the_same_snapshot() {
    let mut declaration = declaration(
        DavResourceState::Collection,
        &[
            DavMethod::Options,
            DavMethod::Get,
            DavMethod::Propfind,
            DavMethod::Search,
        ],
    );
    declaration.extensions = DavExtensionSet::from_packages(&[DavExtensionPackage::Search]);
    declaration.search = DavSearchCapabilities {
        grammars: &[DavSearchGrammar::BASICSEARCH],
    };
    declaration.compatibility.ms_author_via = true;
    let snapshot = plan_capabilities::<Unlimited>(declaration).expect("valid snapshot");
    let options = options_response(&snapshot);
    assert_eq!(options.status, StatusCode::OK);
    assert_eq!(options.headers.get(ALLOW), Some(snapshot.allow_header()));
    assert_eq!(options.headers.get("DAV").expect("DAV header"), "1");
    assert_eq!(
        options.headers.get("DASL").expect("DASL header"),
        "<DAV:basicsearch>"
    );
    assert_eq!(options.headers.get("MS-Author-Via").expect("compat"), "DAV");
    assert_eq!(
        gate_method(Some(DavMethod::Search), &snapshot),
        Ok(DavMethod::Search)
    );
    assert_eq!(
        gate_method(Some(DavMethod::Put), &snapshot),
        Err(DavMethodGateError::MethodNotAllowed)
    );
    let rejected = method_not_allowed_response(&snapshot);
    assert_eq!(rejected.headers.get(ALLOW), options.headers.get(ALLOW));
    assert_eq!(
        rejected.headers.get(CACHE_CONTROL).expect("cache"),
        "no-store"
    );
}

#[test]
fn deltav_resource_states_keep_method_body_property_and_report_discovery_on_one_snapshot() {
    for state in [
        DavVersioningState::Versionable,
        DavVersioningState::CheckedIn,
        DavVersioningState::CheckedOut,
        DavVersioningState::Version,
    ] {
        let mut methods = vec![DavMethod::Options, DavMethod::Report];
        if state != DavVersioningState::Version {
            methods.push(DavMethod::VersionControl);
        }
        let mut declaration = declaration(DavResourceState::File, &methods);
        declaration.extensions =
            DavExtensionSet::from_packages(&[DavExtensionPackage::VersionControl]);
        declaration.versioning = DavVersioningCapabilities {
            state,
            ..DavVersioningCapabilities::default()
        };
        let snapshot = plan_capabilities::<Unlimited>(declaration).expect("DeltaV snapshot");

        let options = options_response(&snapshot);
        let rejected = method_not_allowed_response(&snapshot);
        assert_eq!(options.headers.get(ALLOW), Some(snapshot.allow_header()));
        assert_eq!(rejected.headers.get(ALLOW), Some(snapshot.allow_header()));
        assert_eq!(
            snapshot.dispatches(DavMethod::Report),
            snapshot.allows(DavMethod::Report)
        );
        assert_eq!(
            snapshot.body_policy(DavMethod::Report, 512),
            Ok(Some(DavBodyPolicy::BoundedXml { maximum: 512 }))
        );
        assert!(snapshot.supports(DavMethod::Report));
        assert!(snapshot.supports_report(DavReportType::ExpandProperty));
        assert_eq!(
            snapshot.supports_report(DavReportType::VersionTree),
            state != DavVersioningState::Versionable
        );

        let version_control = state != DavVersioningState::Version;
        assert_eq!(
            snapshot.supports(DavMethod::VersionControl),
            version_control
        );
        assert_eq!(snapshot.allows(DavMethod::VersionControl), version_control);
        assert_eq!(
            snapshot.dispatches(DavMethod::VersionControl),
            version_control
        );
        assert_eq!(
            snapshot.body_policy(DavMethod::VersionControl, 512),
            if version_control {
                Ok(Some(DavBodyPolicy::BoundedXml { maximum: 512 }))
            } else {
                Err(DavMethodGateError::MethodNotAllowed)
            }
        );

        assert_eq!(
            snapshot.supports_live_property(DavLiveProperty::CheckedIn),
            state == DavVersioningState::CheckedIn
        );
        assert_eq!(
            snapshot.supports_live_property(DavLiveProperty::CheckedOut),
            state == DavVersioningState::CheckedOut
        );
        assert_eq!(
            snapshot.supports_live_property(DavLiveProperty::VersionName),
            state == DavVersioningState::Version
        );
        assert_eq!(
            snapshot.supports_live_property(DavLiveProperty::AutoVersion),
            matches!(
                state,
                DavVersioningState::CheckedIn | DavVersioningState::CheckedOut
            )
        );
        assert_eq!(
            options.headers.get("DAV").expect("DAV header"),
            "1, version-control"
        );
    }
}

#[test]
fn deltav_runtime_facts_reject_inapplicable_auto_checkout_and_delete_policy() {
    let locking_methods = [DavMethod::Options, DavMethod::Lock, DavMethod::Unlock];
    let mut invalid_state = declaration(DavResourceState::File, &locking_methods);
    invalid_state.locking = DavLockingCapability::Class2;
    invalid_state.extensions =
        DavExtensionSet::from_packages(&[DavExtensionPackage::VersionControl]);
    invalid_state.versioning = DavVersioningCapabilities {
        state: DavVersioningState::CheckedIn,
        auto_version: DavAutoVersion::Checkout,
        write_locked: true,
        auto_checkout_lock: true,
        allow_version_delete: false,
    };
    assert_eq!(
        plan_capabilities::<Unlimited>(invalid_state),
        Err(DavCapabilityPlanError::AutoCheckoutLockNotApplicable)
    );

    let mut invalid_mode = declaration(DavResourceState::File, &locking_methods);
    invalid_mode.locking = DavLockingCapability::Class2;
    invalid_mode.extensions =
        DavExtensionSet::from_packages(&[DavExtensionPackage::VersionControl]);
    invalid_mode.versioning = DavVersioningCapabilities {
        state: DavVersioningState::CheckedOut,
        auto_version: DavAutoVersion::CheckoutCheckin,
        write_locked: true,
        auto_checkout_lock: true,
        allow_version_delete: false,
    };
    assert_eq!(
        plan_capabilities::<Unlimited>(invalid_mode.clone()),
        Err(DavCapabilityPlanError::AutoCheckoutLockWithoutApplicableMode)
    );
    invalid_mode.versioning.auto_version = DavAutoVersion::None;
    assert_eq!(
        plan_capabilities::<Unlimited>(invalid_mode),
        Err(DavCapabilityPlanError::AutoCheckoutLockWithoutApplicableMode)
    );

    let mut invalid_delete = declaration(DavResourceState::File, &[DavMethod::Options]);
    invalid_delete.extensions =
        DavExtensionSet::from_packages(&[DavExtensionPackage::VersionControl]);
    invalid_delete.versioning = DavVersioningCapabilities {
        state: DavVersioningState::Versionable,
        allow_version_delete: true,
        ..DavVersioningCapabilities::default()
    };
    assert_eq!(
        plan_capabilities::<Unlimited>(invalid_delete),
        Err(DavCapabilityPlanError::VersionDeletePolicyNotApplicable)
    );

    let mut write_locked_without_class2 =
        declaration(DavResourceState::File, &[DavMethod::Options]);
    write_locked_without_class2.extensions =
        DavExtensionSet::from_packages(&[DavExtensionPackage::VersionControl]);
    write_locked_without_class2.versioning = DavVersioningCapabilities {
        state: DavVersioningState::CheckedIn,
        write_locked: true,
        ..DavVersioningCapabilities::default()
    };
    assert_eq!(
        plan_capabilities::<Unlimited>(write_locked_without_class2),
        Err(DavCapabilityPlanError::WriteLockWithoutClass2)
    );

    let mut package_without_target = declaration(DavResourceState::File, &[DavMethod::Options]);
    package_without_target.extensions =
        DavExtensionSet::from_packages(&[DavExtensionPackage::VersionControl]);
    assert_eq!(
        plan_capabilities::<Unlimited>(package_without_target),
        Err(DavCapabilityPlanError::VersionControlWithoutTarget)
    );

    let mut target_without_package = declaration(DavResourceState::File, &[DavMethod::Options]);
    target_without_package.versioning.state = DavVersioningState::CheckedIn;
    assert_eq!(
        plan_capabilities::<Unlimited>(target_without_package),
        Err(DavCapabilityPlanError::VersioningTargetWithoutPackage)
    );

    for state in [DavVersioningState::Versionable, DavVersioningState::Version] {
        let mut invalid_auto_version = declaration(DavResourceState::File, &[DavMethod::Options]);
        invalid_auto_version.extensions =
            DavExtensionSet::from_packages(&[DavExtensionPackage::VersionControl]);
        invalid_auto_version.versioning = DavVersioningCapabilities {
            state,
            auto_version: DavAutoVersion::Checkout,
            ..DavVersioningCapabilities::default()
        };
        assert_eq!(
            plan_capabilities::<Unlimited>(invalid_auto_version),
            Err(DavCapabilityPlanError::AutoVersionNotApplicable),
            "{state:?}"
        );
    }
}

#[test]
fn unmapped_targets_keep_allow_narrow_while_dispatching_not_found_methods() {
    let mut declaration = declaration(
        DavResourceState::Unmapped,
        &[
            DavMethod::Options,
            DavMethod::Put,
            DavMethod::Mkcol,
            DavMethod::Lock,
            DavMethod::Unlock,
        ],
    );
    declaration.locking = DavLockingCapability::Class2;
    let snapshot = plan_capabilities::<Unlimited>(declaration).expect("valid unmapped snapshot");

    assert_eq!(snapshot.allow_header(), "OPTIONS, PUT, MKCOL, LOCK, UNLOCK");
    for method in [
        DavMethod::Get,
        DavMethod::Head,
        DavMethod::Delete,
        DavMethod::Copy,
        DavMethod::Move,
        DavMethod::Propfind,
        DavMethod::Proppatch,
    ] {
        assert!(!snapshot.allows(method));
        assert!(snapshot.dispatches(method));
        assert_eq!(gate_method(Some(method), &snapshot), Ok(method));
        assert!(snapshot.body_policy(method, 1024).is_ok());
    }

    let rejected = method_not_allowed_response(&snapshot);
    assert_eq!(
        rejected.headers.get(ALLOW).expect("405 Allow header"),
        "OPTIONS, PUT, MKCOL, LOCK, UNLOCK"
    );
}

/// The three method sets, as their docs describe them: `methods` is what this principal may use
/// and `Allow` renders; `supported_methods` adds every method the advertised packages define for
/// the target's state (RFC 3253 §3.1.3 `DAV:supported-method-set`); `dispatches` is `methods`
/// plus the unmapped-target methods.
#[test]
fn method_sets_follow_their_documented_definitions() {
    let mut versioned = declaration(
        DavResourceState::File,
        &[DavMethod::Options, DavMethod::Propfind],
    );
    versioned.extensions = DavExtensionSet::from_packages(&[DavExtensionPackage::VersionControl]);
    versioned.versioning = DavVersioningCapabilities {
        state: DavVersioningState::CheckedIn,
        ..DavVersioningCapabilities::default()
    };
    let snapshot = plan_capabilities::<Unlimited>(versioned).expect("versioned snapshot");
    // REPORT comes from the version-control package; this principal is not allowed to use it.
    assert!(snapshot.supports(DavMethod::Report));
    assert!(snapshot.supported_methods().contains(DavMethod::Report));
    assert!(!snapshot.allows(DavMethod::Report));
    assert!(!snapshot.dispatches(DavMethod::Report));
    assert!(snapshot.supports(DavMethod::Propfind) && snapshot.allows(DavMethod::Propfind));
    assert_eq!(snapshot.allow_header(), "OPTIONS, PROPFIND");

    let unmapped = plan_capabilities::<Unlimited>(declaration(
        DavResourceState::Unmapped,
        &[DavMethod::Options],
    ))
    .expect("unmapped snapshot");
    assert!(unmapped.dispatches(DavMethod::Delete));
    assert!(!unmapped.allows(DavMethod::Delete));
    assert!(!unmapped.supports(DavMethod::Delete));
}
