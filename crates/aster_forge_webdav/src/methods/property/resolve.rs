//! Live-property requirement planning, PROPFIND value resolution, and the materialization
//! budget.

use crate::{
    discovery::capability::{DavCapabilitySnapshot, DavResourceState},
    discovery::extension::{DavExtensionPackage, DavLiveProperty},
    path::DavPath,
    ports::backend::{DavMetaData, DavProp},
    wire::xml::response::{
        DavMultiStatusItem, DavPropStat, dav_element, dav_lock_discovery_element,
        dav_property_name_element, dav_property_text_element, dav_supported_lock_element,
    },
    wire::xml::{DavPropertyElement, DavPropfindRequest, DavRequestedProperty, DavXmlElement},
};
use aster_forge_logging::{FailureEdge, debug, warn};
use aster_forge_utils::http_validators;

use super::elements::{
    current_principal_element, relexicalize, required_href_element, required_uri_text,
    resource_type_element, supported_live_property_set, supported_method_set,
    supported_query_grammar_set, supported_report_set,
};
use super::{
    DavLivePropertyError, DavLivePropertyEvaluationError, DavLivePropertyProvider,
    DavLivePropertyRequirements, DavLivePropertyValueSnapshot, DavPropertyMaterializationLimits,
    DavPropertyProtection, DavQuotaSnapshot, LiveMetadata, format_creation_date, propstat_groups,
};

/// Computes the value groups required by one PROPFIND selection without allocating.
///
/// `propname` lists names without values (RFC 4918 §9.1), so it selects only the groups that
/// decide whether a name is defined: `metadata`, `dead_properties`, and `quota` or
/// `extension_values` when a catalog property's existence depends on them. It never selects
/// `locks`, `current_principal`, `sync_token` or `add_member`.
#[must_use]
pub fn live_property_requirements(
    snapshot: &DavCapabilitySnapshot,
    request: &DavPropfindRequest,
) -> DavLivePropertyRequirements {
    let mut requirements = DavLivePropertyRequirements::default();
    match request {
        DavPropfindRequest::AllProp { include } => {
            requirements.metadata = true;
            requirements.locks = snapshot.declaration().compliance.class1;
            requirements.dead_properties = true;
            requirements.current_principal =
                snapshot.supports_extension(DavExtensionPackage::CurrentPrincipal);
            for property in include {
                add_requirement(snapshot, property, &mut requirements);
            }
        }
        // RFC 4918 §9.1: propname requests "a list of names of all the properties defined on the
        // resource", and §14.21 "only a list of property names", so no value is rendered. Fetch
        // only the groups that decide whether a name is defined: the dead-property store lists
        // dead names, and each catalog property's `NameSource` says which group, if any, decides
        // its own name. Lock records, the principal, the sync token and the add-member href are
        // never read: those names are decided by the capability snapshot.
        DavPropfindRequest::PropName => {
            requirements.dead_properties = true;
            for property in catalog_properties(snapshot) {
                match name_source(snapshot, property) {
                    NameSource::Snapshot(_) => {}
                    NameSource::Metadata(_) => requirements.metadata = true,
                    NameSource::Quota(_) => requirements.quota = true,
                    NameSource::ExtensionValue => requirements.extension_values = true,
                }
            }
        }
        DavPropfindRequest::Prop(properties) => {
            for property in properties {
                add_requirement(snapshot, property, &mut requirements);
            }
        }
    }
    requirements
}

/// Fetches one product snapshot and composes a capability-driven PROPFIND item.
///
/// # Errors
///
/// Returns an error when the provider fails or required live-property values are missing.
pub async fn build_live_propfind_item_with_provider<P: DavLivePropertyProvider>(
    provider: &P,
    path: &DavPath,
    href: String,
    snapshot: &DavCapabilitySnapshot,
    request: &DavPropfindRequest,
    limits: DavPropertyMaterializationLimits,
) -> Result<DavMultiStatusItem, DavLivePropertyEvaluationError> {
    let requirements = live_property_requirements(snapshot, request);
    let values = provider.live_property_values(path, requirements).await?;
    build_live_propfind_item(href, snapshot, request, &values, limits).map_err(Into::into)
}

/// Composes properties within item-count and retained-value byte limits before serialization.
///
/// # Errors
/// Returns a property error when values are invalid or materialization exceeds the limits.
pub fn build_live_propfind_item<V: DavLivePropertyValueSnapshot>(
    href: String,
    snapshot: &DavCapabilitySnapshot,
    request: &DavPropfindRequest,
    values: &V,
    limits: DavPropertyMaterializationLimits,
) -> Result<DavMultiStatusItem, DavLivePropertyError> {
    let mut budget = PropertyBudget {
        bytes: limits.maximum_bytes,
        properties: limits.maximum_properties,
    };
    if budget.bytes == 0 || budget.properties == 0 {
        return Err(DavLivePropertyError::LimitExceeded);
    }
    let stored = values.metadata();
    let etag = stored.and_then(DavMetaData::etag);
    let metadata = LiveMetadata::read(stored, values.display_name(), etag.as_ref());

    let groups = match request {
        DavPropfindRequest::AllProp { include } => {
            let mut ok = Vec::new();
            for property in catalog_properties(snapshot) {
                if property_in_allprop(property)
                    && let Some(element) = resolve_live_property(
                        snapshot,
                        values,
                        metadata,
                        property,
                        &canonical_property(property),
                        budget.bytes,
                    )?
                {
                    push_property(&mut budget, &mut ok, element)?;
                }
            }
            append_all_dead_properties(values.dead_properties(), &mut ok, &mut budget)?;

            let mut missing = Vec::new();
            for requested in include {
                if contains_expanded_name(&ok, requested) {
                    continue;
                }
                match resolve_requested_property(
                    snapshot,
                    values,
                    metadata,
                    requested,
                    budget.bytes,
                )? {
                    Some(element) => push_property(&mut budget, &mut ok, element)?,
                    None => push_property(
                        &mut budget,
                        &mut missing,
                        dav_property_name_element(requested),
                    )?,
                }
            }
            propstat_groups(ok, missing)
        }
        DavPropfindRequest::PropName => property_names(snapshot, values, metadata, &mut budget)?,
        DavPropfindRequest::Prop(requested) => {
            let mut ok = Vec::new();
            let mut missing = Vec::new();
            let mut seen = std::collections::HashSet::new();
            for property in requested {
                if !seen.insert((property.namespace.as_deref(), property.name.as_str())) {
                    continue;
                }
                match resolve_requested_property(
                    snapshot,
                    values,
                    metadata,
                    property,
                    budget.bytes,
                )? {
                    Some(element) => push_property(&mut budget, &mut ok, element)?,
                    None => push_property(
                        &mut budget,
                        &mut missing,
                        dav_property_name_element(property),
                    )?,
                }
            }
            propstat_groups(ok, missing)
        }
    };
    Ok(DavMultiStatusItem::properties(href, groups))
}

fn property_names<V: DavLivePropertyValueSnapshot>(
    snapshot: &DavCapabilitySnapshot,
    values: &V,
    metadata: LiveMetadata<'_>,
    budget: &mut PropertyBudget,
) -> Result<Vec<DavPropStat>, DavLivePropertyError> {
    let mut names = Vec::new();
    for property in catalog_properties(snapshot) {
        if property_is_defined(snapshot, values, metadata, property) {
            push_property(
                budget,
                &mut names,
                dav_property_name_element(&canonical_property(property)),
            )?;
        }
    }
    for (_, name) in writable_dead_properties(values.dead_properties()) {
        push_property(budget, &mut names, dav_property_name_element(&name))?;
    }
    Ok(if names.is_empty() {
        Vec::new()
    } else {
        vec![DavPropStat {
            status: 200,
            properties: names,
            error: None,
        }]
    })
}

/// Whether a PROPPATCH may write a requested property as far as the standard live properties go:
/// [`DavPropertyProtection::Protected`] for a protected live property this snapshot serves, else
/// [`DavPropertyProtection::Writable`] (the product still decides about its own properties).
#[must_use]
pub fn live_property_protection(
    snapshot: &DavCapabilitySnapshot,
    requested: &DavRequestedProperty,
) -> DavPropertyProtection {
    let protected = live_property(requested).is_some_and(|property| {
        (is_base_property(property) || snapshot.supports_live_property(property))
            && property_is_protected(property)
    });
    if protected {
        DavPropertyProtection::Protected
    } else {
        DavPropertyProtection::Writable
    }
}

pub(super) const BASE_LIVE_PROPERTIES: [DavLiveProperty; 10] = [
    DavLiveProperty::CreationDate,
    DavLiveProperty::DisplayName,
    DavLiveProperty::GetContentLanguage,
    DavLiveProperty::GetContentLength,
    DavLiveProperty::GetContentType,
    DavLiveProperty::GetEtag,
    DavLiveProperty::GetLastModified,
    DavLiveProperty::LockDiscovery,
    DavLiveProperty::ResourceType,
    DavLiveProperty::SupportedLock,
];

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "the arms name the properties the engine requires itself; every other property of the \
              catalog, and any added to it, is an extension value the product supplies"
)]
fn add_requirement(
    snapshot: &DavCapabilitySnapshot,
    requested: &DavRequestedProperty,
    requirements: &mut DavLivePropertyRequirements,
) {
    let Some(property) = live_property(requested) else {
        requirements.dead_properties = true;
        return;
    };
    if !is_base_property(property) && !snapshot.supports_live_property(property) {
        requirements.dead_properties = true;
        return;
    }
    match property {
        DavLiveProperty::CreationDate
        | DavLiveProperty::DisplayName
        | DavLiveProperty::GetContentLanguage
        | DavLiveProperty::GetContentLength
        | DavLiveProperty::GetContentType
        | DavLiveProperty::GetEtag
        | DavLiveProperty::GetLastModified
        | DavLiveProperty::ResourceType => requirements.metadata = true,
        DavLiveProperty::LockDiscovery => requirements.locks = true,
        // RFC 4918 §15.10: supportedlock lists the lock capabilities of the resource, which the
        // snapshot's locking capability decides; it needs no lock record.
        DavLiveProperty::SupportedLock => {}
        DavLiveProperty::QuotaAvailableBytes | DavLiveProperty::QuotaUsedBytes => {
            requirements.quota |= snapshot.supports_extension(DavExtensionPackage::Quota);
        }
        DavLiveProperty::CurrentUserPrincipal => {
            requirements.current_principal |=
                snapshot.supports_extension(DavExtensionPackage::CurrentPrincipal);
        }
        DavLiveProperty::SyncToken => {
            requirements.sync_token |=
                snapshot.supports_extension(DavExtensionPackage::CollectionSync);
        }
        DavLiveProperty::AddMember => {
            requirements.add_member |= snapshot.supports_extension(DavExtensionPackage::AddMember);
        }
        _ => requirements.extension_values |= snapshot.supports_live_property(property),
    }
}

/// Yields the live properties of this target: the base RFC 4918 properties, then each extension
/// property the snapshot allows. A package's descriptor lists every property it can define; the
/// snapshot drops those the target's state excludes (RFC 3253 §3.1.4: only supported properties).
pub(super) fn catalog_properties(
    snapshot: &DavCapabilitySnapshot,
) -> impl Iterator<Item = DavLiveProperty> + '_ {
    BASE_LIVE_PROPERTIES.into_iter().chain(
        snapshot
            .extensions()
            .iter()
            .flat_map(|package| package.descriptor().live_properties.iter().copied())
            .filter(|property| snapshot.supports_live_property(*property)),
    )
}

fn property_in_allprop(property: DavLiveProperty) -> bool {
    is_base_property(property) || property == DavLiveProperty::CurrentUserPrincipal
}

fn property_is_protected(property: DavLiveProperty) -> bool {
    matches!(
        property,
        DavLiveProperty::GetContentLength
            | DavLiveProperty::GetEtag
            | DavLiveProperty::GetLastModified
            | DavLiveProperty::LockDiscovery
            | DavLiveProperty::ResourceType
            | DavLiveProperty::SupportedLock
            | DavLiveProperty::AlternateUriSet
            | DavLiveProperty::PrincipalUrl
            | DavLiveProperty::GroupMembership
            | DavLiveProperty::SupportedPrivilegeSet
            | DavLiveProperty::CurrentUserPrivilegeSet
            | DavLiveProperty::Acl
            | DavLiveProperty::AclRestrictions
            | DavLiveProperty::InheritedAclSet
            | DavLiveProperty::PrincipalCollectionSet
            | DavLiveProperty::SupportedMethodSet
            | DavLiveProperty::SupportedLivePropertySet
            | DavLiveProperty::SupportedReportSet
            | DavLiveProperty::CheckedIn
            | DavLiveProperty::CheckedOut
            | DavLiveProperty::SuccessorSet
            | DavLiveProperty::CheckoutSet
            | DavLiveProperty::VersionName
            | DavLiveProperty::VersionSet
            | DavLiveProperty::RootVersion
            | DavLiveProperty::VersionHistory
            | DavLiveProperty::WorkspaceCheckoutSet
            | DavLiveProperty::Workspace
            | DavLiveProperty::LabelNameSet
            | DavLiveProperty::AutoUpdate
            | DavLiveProperty::BaselineControlledCollection
            | DavLiveProperty::BaselineCollection
            | DavLiveProperty::VersionControlledConfiguration
            | DavLiveProperty::BaselineControlledCollectionSet
            | DavLiveProperty::ActivityVersionSet
            | DavLiveProperty::ActivityCheckoutSet
            | DavLiveProperty::CurrentWorkspaceSet
            | DavLiveProperty::EclipsedSet
            | DavLiveProperty::VersionControlledBindingSet
            | DavLiveProperty::SupportedQueryGrammarSet
            | DavLiveProperty::QuotaAvailableBytes
            | DavLiveProperty::QuotaUsedBytes
            | DavLiveProperty::SyncToken
            | DavLiveProperty::CurrentUserPrincipal
            | DavLiveProperty::OrderingType
            | DavLiveProperty::RedirectLifetime
            | DavLiveProperty::RefTarget
            | DavLiveProperty::ResourceId
            | DavLiveProperty::ParentSet
            | DavLiveProperty::AddMember
    )
}

/// What decides whether a catalog property is defined on the target, and so whether `propname`
/// lists its name (RFC 4918 §9.1). A variant that reads product values carries the only reader
/// of that value group, so `live_property_requirements` derives the `propname` fetch from the
/// variant alone and a name can never read a group the fetch skipped.
#[derive(Clone, Copy)]
enum NameSource {
    /// The capability snapshot alone decides the name; `propname` fetches no value for it.
    Snapshot(bool),
    /// Keeps `metadata`: a content or validator property is defined only when the product has
    /// its value, so `getcontentlanguage` is absent for a resource without a language.
    Metadata(fn(&LiveMetadata<'_>) -> bool),
    /// Keeps `quota`: RFC 4331 §2 omits a quota name "in the case of infinite limits", so
    /// `quota-available-bytes` is listed only when the quota snapshot has a finite limit.
    Quota(fn(Option<DavQuotaSnapshot>) -> bool),
    /// Keeps `extension_values`: an ACL, `DeltaV`, ordering, redirect or binding property is
    /// defined only when the product supplies its XML, so `checked-in` is absent on a resource
    /// that is not checked in.
    ExtensionValue,
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "the arms name the properties the engine names itself; every other property of the \
              catalog, and any added to it, is an extension value the product supplies"
)]
fn name_source(snapshot: &DavCapabilitySnapshot, property: DavLiveProperty) -> NameSource {
    match property {
        DavLiveProperty::CreationDate => {
            NameSource::Metadata(|metadata| metadata.creation_date.is_some())
        }
        DavLiveProperty::DisplayName => {
            NameSource::Metadata(|metadata| metadata.display_name.is_some())
        }
        DavLiveProperty::GetContentLanguage => {
            NameSource::Metadata(|metadata| metadata.content_language.is_some())
        }
        DavLiveProperty::GetContentLength => {
            NameSource::Metadata(|metadata| metadata.content_length.is_some())
        }
        DavLiveProperty::GetContentType => {
            NameSource::Metadata(|metadata| metadata.content_type.is_some())
        }
        DavLiveProperty::GetEtag => NameSource::Metadata(|metadata| metadata.etag.is_some()),
        DavLiveProperty::GetLastModified => {
            NameSource::Metadata(|metadata| metadata.last_modified.is_some())
        }
        // RFC 4918 §15.8: with no locks "the property will be present but contain zero
        // 'activelock' elements", so lock records never decide the `lockdiscovery` name.
        DavLiveProperty::LockDiscovery | DavLiveProperty::SupportedLock => {
            NameSource::Snapshot(snapshot.declaration().compliance.class1)
        }
        DavLiveProperty::ResourceType => {
            NameSource::Snapshot(snapshot.declaration().resource != DavResourceState::Unmapped)
        }
        DavLiveProperty::QuotaAvailableBytes => {
            NameSource::Quota(|quota| quota.and_then(|quota| quota.available_bytes).is_some())
        }
        DavLiveProperty::QuotaUsedBytes => NameSource::Quota(|quota| quota.is_some()),
        DavLiveProperty::SyncToken => {
            NameSource::Snapshot(snapshot.supports_extension(DavExtensionPackage::CollectionSync))
        }
        DavLiveProperty::CurrentUserPrincipal => {
            NameSource::Snapshot(snapshot.supports_extension(DavExtensionPackage::CurrentPrincipal))
        }
        DavLiveProperty::AddMember => {
            NameSource::Snapshot(snapshot.supports_extension(DavExtensionPackage::AddMember))
        }
        DavLiveProperty::SupportedMethodSet
        | DavLiveProperty::SupportedLivePropertySet
        | DavLiveProperty::SupportedReportSet => {
            NameSource::Snapshot(snapshot.supports_extension(DavExtensionPackage::VersionControl))
        }
        DavLiveProperty::SupportedQueryGrammarSet => {
            NameSource::Snapshot(snapshot.supports_extension(DavExtensionPackage::Search))
        }
        _ => NameSource::ExtensionValue,
    }
}

fn property_is_defined<V: DavLivePropertyValueSnapshot>(
    snapshot: &DavCapabilitySnapshot,
    values: &V,
    metadata: LiveMetadata<'_>,
    property: DavLiveProperty,
) -> bool {
    match name_source(snapshot, property) {
        NameSource::Snapshot(defined) => defined,
        NameSource::Metadata(defined) => defined(&metadata),
        NameSource::Quota(defined) => defined(values.quota()),
        NameSource::ExtensionValue => values.extension_value(property).is_some(),
    }
}

fn resolve_requested_property<V: DavLivePropertyValueSnapshot>(
    snapshot: &DavCapabilitySnapshot,
    values: &V,
    metadata: LiveMetadata<'_>,
    requested: &DavRequestedProperty,
    remaining_bytes: usize,
) -> Result<Option<DavPropertyElement>, DavLivePropertyError> {
    let selector_bytes = requested
        .name
        .len()
        .saturating_add(requested.prefix.as_ref().map_or(0, String::len))
        .saturating_add(
            requested
                .namespace
                .as_ref()
                .map_or(0, String::len)
                .saturating_mul(2),
        );
    if selector_bytes > remaining_bytes {
        return Err(DavLivePropertyError::LimitExceeded);
    }
    if let Some(property) = live_property(requested)
        && (is_base_property(property) || snapshot.supports_live_property(property))
    {
        return resolve_live_property(
            snapshot,
            values,
            metadata,
            property,
            requested,
            remaining_bytes,
        )
        .map(|element| element.map(Into::into));
    }
    if let Some(dead) = find_dead_property(values.dead_properties(), requested)
        && dead.xml.as_ref().map_or(0, Vec::len) > remaining_bytes
    {
        return Err(DavLivePropertyError::LimitExceeded);
    }
    Ok(
        find_dead_property(values.dead_properties(), requested)
            .map(DavPropertyElement::from_stored),
    )
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "the arms name the properties the engine renders itself; every other property of the \
              catalog, and any added to it, is an extension value the product supplies"
)]
fn check_property_source_size<V: DavLivePropertyValueSnapshot>(
    values: &V,
    metadata: LiveMetadata<'_>,
    property: DavLiveProperty,
    remaining_bytes: usize,
) -> Result<(), DavLivePropertyError> {
    let source_bytes = match property {
        DavLiveProperty::DisplayName => metadata.display_name.map_or(0, str::len),
        DavLiveProperty::GetContentLanguage => metadata.content_language.map_or(0, str::len),
        DavLiveProperty::GetContentType => metadata.content_type.map_or(0, str::len),
        // Rendering adds the two quotes of an opaque-tag (RFC 9110 §8.8.3).
        DavLiveProperty::GetEtag => metadata
            .etag
            .map_or(0, |value| value.as_str().len().saturating_add(2)),
        DavLiveProperty::SyncToken => values.sync_token().map_or(0, str::len),
        DavLiveProperty::AddMember => values.add_member_href().map_or(0, str::len),
        _ => 0,
    };
    if source_bytes > remaining_bytes {
        return Err(DavLivePropertyError::LimitExceeded);
    }
    if let Some(element) = values.extension_value(property) {
        // Checked before the value is copied.
        if element.content_bytes() > remaining_bytes {
            return Err(DavLivePropertyError::LimitExceeded);
        }
    }
    Ok(())
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "the arms name the properties the engine renders itself; every other property of the \
              catalog, and any added to it, is an extension value the product supplies"
)]
fn resolve_live_property<V: DavLivePropertyValueSnapshot>(
    snapshot: &DavCapabilitySnapshot,
    values: &V,
    metadata: LiveMetadata<'_>,
    property: DavLiveProperty,
    requested: &DavRequestedProperty,
    remaining_bytes: usize,
) -> Result<Option<DavXmlElement>, DavLivePropertyError> {
    check_property_source_size(values, metadata, property, remaining_bytes)?;
    let element = match property {
        DavLiveProperty::CreationDate => metadata
            .creation_date
            .map(|value| dav_property_text_element(requested, format_creation_date(value))),
        DavLiveProperty::DisplayName => metadata
            .display_name
            .map(|value| dav_property_text_element(requested, value)),
        DavLiveProperty::GetContentLanguage => metadata
            .content_language
            .map(|value| dav_property_text_element(requested, value)),
        DavLiveProperty::GetContentLength => metadata
            .content_length
            .map(|value| dav_property_text_element(requested, value.to_string())),
        DavLiveProperty::GetContentType => metadata
            .content_type
            .map(|value| dav_property_text_element(requested, value)),
        // RFC 4918 §15.6: getetag "MUST" be the `ETag` header's value, so both render the
        // same bare value the same way (RFC 9110 §8.8.3).
        DavLiveProperty::GetEtag => metadata
            .etag
            .map(|value| dav_property_text_element(requested, value.quoted())),
        DavLiveProperty::GetLastModified => match metadata.last_modified {
            Some(value) => Some(dav_property_text_element(
                requested,
                #[expect(
                    clippy::map_err_ignore,
                    reason = "`InvalidHttpDate` is the only failure of `try_format_http_date`, \
                              which `InvalidRepresentation` names with the property"
                )]
                http_validators::try_format_http_date(value)
                    .map_err(|_| DavLivePropertyError::InvalidRepresentation { property })?,
            )),
            None => None,
        },
        DavLiveProperty::ResourceType => resource_type_element(snapshot, requested),
        DavLiveProperty::SupportedLock => {
            let element = if snapshot.declaration().locking
                == crate::discovery::capability::DavLockingCapability::Class2
            {
                dav_supported_lock_element()
            } else {
                dav_element("supportedlock")
            };
            Some(relexicalize(element, requested))
        }
        DavLiveProperty::LockDiscovery => Some(relexicalize(
            dav_lock_discovery_element(&values.active_locks().render()),
            requested,
        )),
        DavLiveProperty::SupportedMethodSet => Some(supported_method_set(snapshot, requested)),
        DavLiveProperty::SupportedLivePropertySet => {
            Some(supported_live_property_set(snapshot, requested))
        }
        DavLiveProperty::SupportedReportSet => Some(supported_report_set(snapshot, requested)),
        DavLiveProperty::SupportedQueryGrammarSet => {
            Some(supported_query_grammar_set(snapshot, requested))
        }
        DavLiveProperty::QuotaUsedBytes => match values.quota() {
            Some(quota) => Some(dav_property_text_element(
                requested,
                quota.used_bytes.to_string(),
            )),
            None if matches!(
                snapshot.declaration().resource,
                DavResourceState::Collection | DavResourceState::MountRoot
            ) =>
            {
                return Err(DavLivePropertyError::MissingRequiredValue { property });
            }
            None => None,
        },
        DavLiveProperty::QuotaAvailableBytes => values.quota().and_then(|quota| {
            quota
                .available_bytes
                .map(|value| dav_property_text_element(requested, value.to_string()))
        }),
        DavLiveProperty::SyncToken => {
            Some(required_uri_text(values.sync_token(), property, requested)?)
        }
        DavLiveProperty::CurrentUserPrincipal => Some(current_principal_element(
            values.current_principal(),
            requested,
        )?),
        DavLiveProperty::AddMember => Some(required_href_element(
            values.add_member_href(),
            property,
            requested,
        )?),
        _ => values
            .extension_value(property)
            .cloned()
            .map(|element| relexicalize(element, requested)),
    };
    Ok(element)
}

struct PropertyBudget {
    bytes: usize,
    properties: usize,
}

fn push_property(
    budget: &mut PropertyBudget,
    output: &mut Vec<DavPropertyElement>,
    property: impl Into<DavPropertyElement>,
) -> Result<(), DavLivePropertyError> {
    let property = property.into();
    budget.properties = budget
        .properties
        .checked_sub(1)
        .ok_or(DavLivePropertyError::LimitExceeded)?;
    budget.bytes = budget
        .bytes
        .checked_sub(property.content_bytes())
        .ok_or(DavLivePropertyError::LimitExceeded)?;
    output.push(property);
    Ok(())
}

/// The stored properties whose names XML can express, each with its name.
///
/// A product can store a name through an API of its own that is no XML name, such as `my prop`.
/// No response can contain it and no request can ask for it, so it is left out; writing it would
/// make the whole response fail.
fn writable_dead_properties(
    dead: &[DavProp],
) -> impl Iterator<Item = (&DavProp, DavRequestedProperty)> {
    // One warning for each process: the rows stay until the product removes them.
    static UNWRITABLE: FailureEdge = FailureEdge::new();
    dead.iter().filter_map(|property| {
        let name = DavRequestedProperty::from(property);
        if dav_property_name_element(&name).to_bytes().is_ok() {
            return Some((property, name));
        }
        if UNWRITABLE.failed() == aster_forge_logging::FailureRun::Started {
            warn!("a stored dead property is left out: its name or namespace is not valid XML");
        } else {
            debug!("a stored dead property is left out: its name or namespace is not valid XML");
        }
        None
    })
}

fn append_all_dead_properties(
    dead: &[DavProp],
    output: &mut Vec<DavPropertyElement>,
    budget: &mut PropertyBudget,
) -> Result<(), DavLivePropertyError> {
    for (property, name) in writable_dead_properties(dead) {
        if !contains_expanded_name(output, &name) {
            if property.xml.as_ref().map_or(0, Vec::len) > budget.bytes {
                return Err(DavLivePropertyError::LimitExceeded);
            }
            push_property(budget, output, DavPropertyElement::from_stored(property))?;
        }
    }
    Ok(())
}

fn find_dead_property<'a>(
    dead: &'a [DavProp],
    requested: &DavRequestedProperty,
) -> Option<&'a DavProp> {
    dead.iter().find(|property| {
        property.name == requested.name
            && property
                .namespace
                .as_deref()
                .filter(|namespace| !namespace.is_empty())
                == requested.namespace.as_deref()
    })
}

fn canonical_property(property: DavLiveProperty) -> DavRequestedProperty {
    DavRequestedProperty {
        name: property.local_name().to_owned(),
        namespace: Some("DAV:".to_owned()),
        prefix: Some("D".to_owned()),
    }
}

fn live_property(requested: &DavRequestedProperty) -> Option<DavLiveProperty> {
    if requested.namespace.as_deref() != Some("DAV:") {
        return None;
    }
    BASE_LIVE_PROPERTIES
        .into_iter()
        .chain(
            DavExtensionPackage::ALL
                .into_iter()
                .flat_map(|package| package.descriptor().live_properties.iter().copied()),
        )
        .find(|property| property.local_name() == requested.name)
}

fn is_base_property(property: DavLiveProperty) -> bool {
    BASE_LIVE_PROPERTIES.contains(&property)
}

fn contains_expanded_name(
    properties: &[DavPropertyElement],
    requested: &DavRequestedProperty,
) -> bool {
    properties.iter().any(|property| {
        property.name() == requested.name && property.namespace() == requested.namespace.as_deref()
    })
}
