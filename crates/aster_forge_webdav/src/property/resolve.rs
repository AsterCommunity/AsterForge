//! Live-property requirement planning, PROPFIND value resolution, and the materialization
//! budget.

use crate::{
    DavCapabilitySnapshot, DavExtensionPackage, DavLiveProperty, DavMultiStatusItem, DavPath,
    DavProp, DavPropStat, DavPropfindRequest, DavRequestedProperty, DavResourceState,
    DavXmlElement, DavXmlNode, dav_dead_property_element, dav_element, dav_lock_discovery_element,
    dav_property_name_element, dav_property_text_element, dav_supported_lock_element,
};
use aster_forge_utils::http_validators;

use super::elements::{
    current_principal_element, relexicalize, required_href_element, required_uri_text,
    resource_type_element, supported_live_property_set, supported_method_set,
    supported_query_grammar_set, supported_report_set,
};
use super::{
    DavLivePropertyError, DavLivePropertyEvaluationError, DavLivePropertyMetadata,
    DavLivePropertyProvider, DavLivePropertyRequirements, DavLivePropertyValueSnapshot,
    DavPropertyMaterializationLimits, DavQuotaSnapshot, format_creation_date, propstat_groups,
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
    let metadata = values.metadata();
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
    metadata: DavLivePropertyMetadata<'_>,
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
    for dead in values.dead_properties() {
        push_property(
            budget,
            &mut names,
            dav_property_name_element(&dead_property_name(dead)),
        )?;
    }
    Ok(if names.is_empty() {
        Vec::new()
    } else {
        vec![DavPropStat {
            status: 200,
            properties: names,
        }]
    })
}

/// Returns whether a requested property is a protected standard live property.
#[must_use]
pub fn is_protected_live_property(
    snapshot: &DavCapabilitySnapshot,
    requested: &DavRequestedProperty,
) -> bool {
    live_property(requested).is_some_and(|property| {
        (is_base_property(property) || snapshot.supports_live_property(property))
            && property_is_protected(property)
    })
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
    Metadata(fn(&DavLivePropertyMetadata<'_>) -> bool),
    /// Keeps `quota`: RFC 4331 §2 omits a quota name "in the case of infinite limits", so
    /// `quota-available-bytes` is listed only when the quota snapshot has a finite limit.
    Quota(fn(Option<DavQuotaSnapshot>) -> bool),
    /// Keeps `extension_values`: an ACL, `DeltaV`, ordering, redirect or binding property is
    /// defined only when the product supplies its XML, so `checked-in` is absent on a resource
    /// that is not checked in.
    ExtensionValue,
}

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
    metadata: DavLivePropertyMetadata<'_>,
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
    metadata: DavLivePropertyMetadata<'_>,
    requested: &DavRequestedProperty,
    remaining_bytes: usize,
) -> Result<Option<DavXmlElement>, DavLivePropertyError> {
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
        );
    }
    if let Some(dead) = find_dead_property(values.dead_properties(), requested)
        && dead.xml.as_ref().map_or(0, Vec::len) > remaining_bytes
    {
        return Err(DavLivePropertyError::LimitExceeded);
    }
    Ok(
        find_dead_property(values.dead_properties(), requested).map(|dead| {
            dav_dead_property_element(
                &dead_property_name(dead),
                Some(requested),
                dead.xml.as_deref(),
            )
        }),
    )
}

fn check_property_source_size<V: DavLivePropertyValueSnapshot>(
    values: &V,
    metadata: DavLivePropertyMetadata<'_>,
    property: DavLiveProperty,
    remaining_bytes: usize,
) -> Result<(), DavLivePropertyError> {
    let source_bytes = match property {
        DavLiveProperty::DisplayName => metadata.display_name.map_or(0, str::len),
        DavLiveProperty::GetContentLanguage => metadata.content_language.map_or(0, str::len),
        DavLiveProperty::GetContentType => metadata.content_type.map_or(0, str::len),
        DavLiveProperty::GetEtag => metadata.etag.map_or(0, str::len),
        DavLiveProperty::SyncToken => values.sync_token().map_or(0, str::len),
        DavLiveProperty::AddMember => values.add_member_href().map_or(0, str::len),
        _ => 0,
    };
    if source_bytes > remaining_bytes {
        return Err(DavLivePropertyError::LimitExceeded);
    }
    if let Some(element) = values.extension_value(property) {
        let mut probe = PropertyBudget {
            bytes: remaining_bytes,
            properties: usize::MAX,
        };
        charge_property_element(&mut probe, element)?;
    }
    Ok(())
}

fn resolve_live_property<V: DavLivePropertyValueSnapshot>(
    snapshot: &DavCapabilitySnapshot,
    values: &V,
    metadata: DavLivePropertyMetadata<'_>,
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
        DavLiveProperty::GetEtag => metadata
            .etag
            .map(|value| dav_property_text_element(requested, value)),
        DavLiveProperty::GetLastModified => match metadata.last_modified {
            Some(value) => Some(dav_property_text_element(
                requested,
                http_validators::try_format_http_date(value)
                    .map_err(|_| DavLivePropertyError::InvalidRepresentation { property })?,
            )),
            None => None,
        },
        DavLiveProperty::ResourceType => resource_type_element(snapshot, requested),
        DavLiveProperty::SupportedLock => {
            let element = if snapshot.declaration().locking == crate::DavLockingCapability::Class2 {
                dav_supported_lock_element()
            } else {
                dav_element("supportedlock")
            };
            Some(relexicalize(element, requested))
        }
        DavLiveProperty::LockDiscovery => Some(relexicalize(
            dav_lock_discovery_element(values.active_locks()),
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
    output: &mut Vec<DavXmlElement>,
    element: DavXmlElement,
) -> Result<(), DavLivePropertyError> {
    budget.properties = budget
        .properties
        .checked_sub(1)
        .ok_or(DavLivePropertyError::LimitExceeded)?;
    charge_property_element(budget, &element)?;
    output.push(element);
    Ok(())
}

fn charge_property_element(
    budget: &mut PropertyBudget,
    root: &DavXmlElement,
) -> Result<(), DavLivePropertyError> {
    let mut pending = vec![root];
    while let Some(element) = pending.pop() {
        let mut bytes = std::mem::size_of::<DavXmlElement>()
            .saturating_add(element.name.len())
            .saturating_add(element.prefix.as_ref().map_or(0, String::len))
            .saturating_add(element.namespace.as_ref().map_or(0, String::len));
        for (key, value) in element.namespaces.iter().chain(&element.attributes) {
            bytes = bytes
                .saturating_add(key.len())
                .saturating_add(value.len())
                .saturating_add(std::mem::size_of::<(String, String)>());
        }
        for child in &element.children {
            bytes = bytes.saturating_add(std::mem::size_of::<DavXmlNode>());
            match child {
                DavXmlNode::Element(child) => pending.push(child),
                DavXmlNode::Text(value) | DavXmlNode::CData(value) | DavXmlNode::Comment(value) => {
                    bytes = bytes.saturating_add(value.len());
                }
                DavXmlNode::ProcessingInstruction(target, value) => {
                    bytes = bytes
                        .saturating_add(target.len())
                        .saturating_add(value.as_ref().map_or(0, String::len));
                }
            }
        }
        budget.bytes = budget
            .bytes
            .checked_sub(bytes)
            .ok_or(DavLivePropertyError::LimitExceeded)?;
    }
    Ok(())
}

fn append_all_dead_properties(
    dead: &[DavProp],
    output: &mut Vec<DavXmlElement>,
    budget: &mut PropertyBudget,
) -> Result<(), DavLivePropertyError> {
    for property in dead {
        let name = dead_property_name(property);
        if !contains_expanded_name(output, &name) {
            if property.xml.as_ref().map_or(0, Vec::len) > budget.bytes {
                return Err(DavLivePropertyError::LimitExceeded);
            }
            push_property(
                budget,
                output,
                dav_dead_property_element(&name, None, property.xml.as_deref()),
            )?;
        }
    }
    Ok(())
}

fn find_dead_property<'a>(
    dead: &'a [DavProp],
    requested: &DavRequestedProperty,
) -> Option<&'a DavProp> {
    dead.iter().find(|property| {
        property.name == requested.name && property.namespace == requested.namespace
    })
}

fn dead_property_name(property: &DavProp) -> DavRequestedProperty {
    DavRequestedProperty {
        name: property.name.clone(),
        namespace: property.namespace.clone(),
        prefix: property.prefix.clone(),
    }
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

fn contains_expanded_name(elements: &[DavXmlElement], requested: &DavRequestedProperty) -> bool {
    elements
        .iter()
        .any(|element| element.name == requested.name && element.namespace == requested.namespace)
}
