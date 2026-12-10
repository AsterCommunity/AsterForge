//! Declaration validation passes and discovery header rendering used by the planner.

use aster_forge_utils::url::parse_url;
use aster_forge_xml::is_valid_xml_local_name;
use headers::Mime;
use http::HeaderValue;

use crate::discovery::extension::{
    DavExtensionPackage, DavLiveProperty, DavReportType, extension_methods,
};
use crate::wire::request::{DavMethod, DavMethodSet};

use super::error::DavCapabilityPlanError;
use super::{
    DavAutoVersion, DavCapabilityDeclaration, DavLockingCapability, DavPartialPutCapability,
    DavPatchCapability, DavPatchFormat, DavPrivateUpdateRangeCapability, DavSearchGrammar,
    DavVersioningState,
};

pub(super) fn validate_base_methods(
    declaration: &mut DavCapabilityDeclaration,
) -> Result<(), DavCapabilityPlanError> {
    if !declaration.methods.contains(DavMethod::Options) {
        return Err(DavCapabilityPlanError::OptionsMissing);
    }
    if declaration.methods.contains(DavMethod::Get) {
        declaration.methods = declaration.methods.with(DavMethod::Head);
    }
    if declaration.methods.contains(DavMethod::Head)
        && !declaration.methods.contains(DavMethod::Get)
    {
        return Err(DavCapabilityPlanError::HeadWithoutGet);
    }
    Ok(())
}

pub(super) fn validate_compliance(
    declaration: &DavCapabilityDeclaration,
) -> Result<(), DavCapabilityPlanError> {
    let locking_enabled = declaration.locking == DavLockingCapability::Class2;
    if locking_enabled && !declaration.compliance.class1 {
        return Err(DavCapabilityPlanError::Class2WithoutClass1);
    }
    if declaration.compliance.class3 && !declaration.compliance.class1 {
        return Err(DavCapabilityPlanError::Class3WithoutClass1);
    }
    let has_lock_method = declaration.methods.contains(DavMethod::Lock)
        || declaration.methods.contains(DavMethod::Unlock);
    let has_lock_methods = declaration.methods.contains(DavMethod::Lock)
        && declaration.methods.contains(DavMethod::Unlock);
    if (has_lock_method || locking_enabled) && !has_lock_methods {
        return Err(DavCapabilityPlanError::Class2WithoutLockMethods);
    }
    if has_lock_methods && !locking_enabled {
        return Err(DavCapabilityPlanError::LockMethodsWithoutClass2);
    }
    Ok(())
}

pub(super) fn validate_extensions(
    declaration: &DavCapabilityDeclaration,
) -> Result<(), DavCapabilityPlanError> {
    if !declaration.compliance.class1
        && let Some(package) = declaration.extensions.iter().next()
    {
        return Err(DavCapabilityPlanError::ExtensionWithoutClass1 { package });
    }
    for package in declaration.extensions.iter() {
        let descriptor = package.descriptor();
        for required in descriptor.prerequisites.iter() {
            if !declaration.extensions.contains(required) {
                return Err(DavCapabilityPlanError::ExtensionMissingPrerequisite {
                    package,
                    required,
                });
            }
        }
        if !descriptor.resources.contains(declaration.resource) {
            return Err(DavCapabilityPlanError::ExtensionNotApplicable {
                package,
                resource: declaration.resource,
            });
        }
    }
    let has_version_control = declaration
        .extensions
        .contains(DavExtensionPackage::VersionControl);
    if has_version_control && declaration.versioning.state == DavVersioningState::Unsupported {
        return Err(DavCapabilityPlanError::VersionControlWithoutTarget);
    }
    if !has_version_control && declaration.versioning.state != DavVersioningState::Unsupported {
        return Err(DavCapabilityPlanError::VersioningTargetWithoutPackage);
    }
    if declaration.versioning.auto_version != DavAutoVersion::None
        && !matches!(
            declaration.versioning.state,
            DavVersioningState::CheckedIn | DavVersioningState::CheckedOut
        )
    {
        return Err(DavCapabilityPlanError::AutoVersionNotApplicable);
    }
    if declaration.versioning.write_locked && declaration.locking != DavLockingCapability::Class2 {
        return Err(DavCapabilityPlanError::WriteLockWithoutClass2);
    }
    if declaration.versioning.auto_checkout_lock
        && (!declaration.versioning.write_locked
            || declaration.versioning.state != DavVersioningState::CheckedOut)
    {
        return Err(DavCapabilityPlanError::AutoCheckoutLockNotApplicable);
    }
    if declaration.versioning.auto_checkout_lock
        && !matches!(
            declaration.versioning.auto_version,
            DavAutoVersion::CheckoutUnlockedCheckin
                | DavAutoVersion::Checkout
                | DavAutoVersion::LockedCheckout
        )
    {
        return Err(DavCapabilityPlanError::AutoCheckoutLockWithoutApplicableMode);
    }
    if declaration.versioning.allow_version_delete
        && declaration.versioning.state != DavVersioningState::Version
    {
        return Err(DavCapabilityPlanError::VersionDeletePolicyNotApplicable);
    }
    let search_enabled = declaration.extensions.contains(DavExtensionPackage::Search);
    if search_enabled {
        if !declaration
            .search
            .grammars
            .contains(&DavSearchGrammar::BASICSEARCH)
        {
            return Err(DavCapabilityPlanError::SearchWithoutBasicSearch);
        }
        validate_search_grammars(declaration.search.grammars)?;
    } else if !declaration.search.grammars.is_empty() {
        return Err(DavCapabilityPlanError::SearchGrammarsWithoutPackage);
    }
    Ok(())
}

pub(super) fn validate_extension_methods(
    declaration: &DavCapabilityDeclaration,
) -> Result<(), DavCapabilityPlanError> {
    if declaration
        .extensions
        .contains(DavExtensionPackage::VersionControl)
        && declaration.methods.contains(DavMethod::VersionControl)
        && !matches!(
            declaration.versioning.state,
            DavVersioningState::Versionable
                | DavVersioningState::CheckedIn
                | DavVersioningState::CheckedOut
        )
    {
        return Err(DavCapabilityPlanError::VersionControlMethodNotApplicable);
    }
    let package_methods = extension_methods_for_declaration(declaration);
    for method in declaration.methods.iter() {
        if is_extension_only_method(method) && !package_methods.contains(method) {
            return Err(DavCapabilityPlanError::ExtensionMethodWithoutPackage { method });
        }
    }
    Ok(())
}

const fn versioning_methods(methods: DavMethodSet, state: DavVersioningState) -> DavMethodSet {
    match state {
        DavVersioningState::Versionable
        | DavVersioningState::CheckedIn
        | DavVersioningState::CheckedOut => methods,
        DavVersioningState::Version => methods.without(DavMethod::VersionControl),
        DavVersioningState::Unsupported => methods
            .without(DavMethod::VersionControl)
            .without(DavMethod::Report),
    }
}

pub(super) fn extension_methods_for_declaration(
    declaration: &DavCapabilityDeclaration,
) -> DavMethodSet {
    let methods = extension_methods(declaration.extensions, declaration.resource);
    if declaration
        .extensions
        .contains(DavExtensionPackage::VersionControl)
    {
        versioning_methods(methods, declaration.versioning.state)
    } else {
        methods
    }
}

pub(super) const fn versioning_report(state: DavVersioningState, report: DavReportType) -> bool {
    match report {
        DavReportType::ExpandProperty => !matches!(state, DavVersioningState::Unsupported),
        DavReportType::VersionTree => matches!(
            state,
            DavVersioningState::CheckedIn
                | DavVersioningState::CheckedOut
                | DavVersioningState::Version
        ),
        _ => true,
    }
}

pub(super) const fn versioning_live_property(
    state: DavVersioningState,
    property: DavLiveProperty,
) -> bool {
    match property {
        DavLiveProperty::CheckedIn => matches!(state, DavVersioningState::CheckedIn),
        DavLiveProperty::CheckedOut => matches!(state, DavVersioningState::CheckedOut),
        DavLiveProperty::AutoVersion => matches!(
            state,
            DavVersioningState::CheckedIn | DavVersioningState::CheckedOut
        ),
        DavLiveProperty::PredecessorSet => matches!(
            state,
            DavVersioningState::CheckedOut | DavVersioningState::Version
        ),
        DavLiveProperty::SuccessorSet
        | DavLiveProperty::CheckoutSet
        | DavLiveProperty::VersionName => matches!(state, DavVersioningState::Version),
        _ => true,
    }
}

const fn is_extension_only_method(method: DavMethod) -> bool {
    matches!(
        method,
        DavMethod::Acl
            | DavMethod::Report
            | DavMethod::VersionControl
            | DavMethod::Checkout
            | DavMethod::Checkin
            | DavMethod::Uncheckout
            | DavMethod::Mkworkspace
            | DavMethod::Update
            | DavMethod::Label
            | DavMethod::Merge
            | DavMethod::BaselineControl
            | DavMethod::Mkactivity
            | DavMethod::Search
            | DavMethod::Orderpatch
            | DavMethod::Mkredirectref
            | DavMethod::Updateredirectref
            | DavMethod::Bind
            | DavMethod::Unbind
            | DavMethod::Rebind
    )
}

pub(super) fn validate_writes(
    declaration: &DavCapabilityDeclaration,
) -> Result<(), DavCapabilityPlanError> {
    let put_enabled = declaration.methods.contains(DavMethod::Put);
    if declaration.writes.partial_put != DavPartialPutCapability::Disabled && !put_enabled {
        return Err(DavCapabilityPlanError::PartialPutWithoutPut);
    }
    let patch_enabled = declaration.methods.contains(DavMethod::Patch);
    let update_range =
        declaration.writes.private_update_range != DavPrivateUpdateRangeCapability::Disabled;
    if update_range && !patch_enabled {
        return Err(DavCapabilityPlanError::PrivateUpdateRangeWithoutPatch);
    }
    match declaration.writes.patch {
        // The sabre/dav partial update is a PATCH format of its own.
        DavPatchCapability::Disabled if patch_enabled && !update_range => {
            Err(DavCapabilityPlanError::PatchWithoutFormats)
        }
        DavPatchCapability::Disabled => Ok(()),
        DavPatchCapability::Formats(_) if !patch_enabled => {
            Err(DavCapabilityPlanError::PatchFormatsWithoutMethod)
        }
        DavPatchCapability::Formats([]) => Err(DavCapabilityPlanError::PatchWithoutFormats),
        DavPatchCapability::Formats(formats) => validate_patch_formats(formats),
    }
}

pub(super) fn render_dav_header(
    declaration: &DavCapabilityDeclaration,
) -> Result<Option<HeaderValue>, DavCapabilityPlanError> {
    let mut rendered = String::new();
    if declaration.compliance.class1 {
        push_token(&mut rendered, "1");
    }
    if declaration.locking == DavLockingCapability::Class2 {
        push_token(&mut rendered, "2");
    }
    if declaration.compliance.class3 {
        push_token(&mut rendered, "3");
    }
    for package in declaration.extensions.iter() {
        if let Some(token) = package.descriptor().dav_token {
            push_token(&mut rendered, token);
        }
    }
    // sabre/dav (https://sabre.io/dav/http-patch/): "you must also return
    // 'sabredav-partialupdate' in the 'DAV:' header".
    if declaration.writes.private_update_range != DavPrivateUpdateRangeCapability::Disabled {
        push_token(&mut rendered, "sabredav-partialupdate");
    }
    if rendered.is_empty() {
        Ok(None)
    } else {
        header_value(&rendered).map(Some)
    }
}

pub(super) fn render_dasl_header(
    declaration: &DavCapabilityDeclaration,
) -> Result<Option<HeaderValue>, DavCapabilityPlanError> {
    if declaration.search.grammars.is_empty() {
        return Ok(None);
    }
    let mut rendered = String::new();
    for grammar in declaration.search.grammars {
        if !rendered.is_empty() {
            rendered.push_str(", ");
        }
        rendered.push('<');
        rendered.push_str(grammar.coded_url);
        rendered.push('>');
    }
    header_value(&rendered).map(Some)
}

fn validate_search_grammars(grammars: &[DavSearchGrammar]) -> Result<(), DavCapabilityPlanError> {
    for (index, grammar) in grammars.iter().enumerate() {
        if grammar.coded_url.is_empty()
            || grammar.coded_url.bytes().any(|byte| {
                byte <= b' ' || byte == b'<' || byte == b'>' || byte == b',' || byte == 0x7f
            })
            || parse_url(grammar.coded_url, "SEARCH grammar coded-URL").is_err()
        {
            return Err(DavCapabilityPlanError::InvalidSearchGrammarCodedUrl {
                index,
                coded_url: grammar.coded_url,
            });
        }
        if !is_valid_xml_local_name(grammar.xml_local_name) {
            return Err(DavCapabilityPlanError::InvalidSearchGrammarXmlLocalName {
                index,
                xml_local_name: grammar.xml_local_name,
            });
        }
        if !grammar.xml_namespace.is_empty()
            && (grammar.xml_namespace.trim() != grammar.xml_namespace
                || parse_url(grammar.xml_namespace, "SEARCH grammar namespace").is_err())
        {
            return Err(DavCapabilityPlanError::InvalidSearchGrammarXmlNamespace {
                index,
                xml_namespace: grammar.xml_namespace,
            });
        }
        if let Some(previous_index) = grammars[..index].iter().position(|previous| {
            previous.coded_url == grammar.coded_url
                || (previous.xml_namespace == grammar.xml_namespace
                    && previous.xml_local_name == grammar.xml_local_name)
        }) {
            return Err(DavCapabilityPlanError::DuplicateSearchGrammar {
                index,
                previous_index,
                coded_url: grammar.coded_url,
                xml_namespace: grammar.xml_namespace,
                xml_local_name: grammar.xml_local_name,
            });
        }
    }
    Ok(())
}

fn validate_patch_formats(formats: &[DavPatchFormat]) -> Result<(), DavCapabilityPlanError> {
    for (index, format) in formats.iter().enumerate() {
        let media_type = format
            .media_type
            .parse::<Mime>()
            .map_err(|_| DavCapabilityPlanError::InvalidPatchMediaType)?;
        for duplicate in &formats[..index] {
            let other = duplicate
                .media_type
                .parse::<Mime>()
                .map_err(|_| DavCapabilityPlanError::InvalidPatchMediaType)?;
            if media_type == other {
                return Err(DavCapabilityPlanError::DuplicatePatchMediaType);
            }
        }
    }
    Ok(())
}

pub(super) fn render_patch_formats(formats: &[DavPatchFormat]) -> String {
    let capacity = formats
        .iter()
        .map(|format| format.media_type.len())
        .sum::<usize>()
        + formats.len().saturating_sub(1) * 2;
    let mut rendered = String::with_capacity(capacity);
    for (index, format) in formats.iter().enumerate() {
        if index != 0 {
            rendered.push_str(", ");
        }
        rendered.push_str(format.media_type);
    }
    rendered
}

pub(super) fn header_value(value: &str) -> Result<HeaderValue, DavCapabilityPlanError> {
    HeaderValue::from_str(value).map_err(|_| DavCapabilityPlanError::InvalidHeaderRepresentation)
}

fn push_token(rendered: &mut String, token: &str) {
    if !rendered.is_empty() {
        rendered.push_str(", ");
    }
    rendered.push_str(token);
}
