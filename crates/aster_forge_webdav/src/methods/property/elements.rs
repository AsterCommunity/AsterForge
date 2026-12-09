//! Live-property value element builders and URI validation.

use crate::{
    discovery::capability::{DavCapabilitySnapshot, DavResourceState},
    discovery::extension::DavLiveProperty,
    wire::xml::response::{
        dav_element, dav_property_child_element, dav_property_name_element,
        dav_property_text_element,
    },
    wire::xml::{DavRequestedProperty, DavXmlElement, DavXmlNode},
};
use aster_forge_utils::url::parse_url;

use super::resolve::catalog_properties;
use super::{DavCurrentPrincipal, DavLivePropertyError};

pub(super) fn supported_method_set(
    snapshot: &DavCapabilitySnapshot,
    requested: &DavRequestedProperty,
) -> DavXmlElement {
    let mut root = dav_property_name_element(requested);
    for method in snapshot.supported_methods().iter() {
        let mut supported = dav_element("supported-method");
        supported
            .attributes
            .insert("name".to_owned(), method.as_str().to_owned());
        root.children.push(DavXmlNode::Element(supported));
    }
    root
}

pub(super) fn supported_live_property_set(
    snapshot: &DavCapabilitySnapshot,
    requested: &DavRequestedProperty,
) -> DavXmlElement {
    let mut root = dav_property_name_element(requested);
    for property in catalog_properties(snapshot) {
        let mut supported = dav_element("supported-live-property");
        let mut prop = dav_element("prop");
        prop.children
            .push(DavXmlNode::Element(dav_element(property.local_name())));
        supported.children.push(DavXmlNode::Element(prop));
        root.children.push(DavXmlNode::Element(supported));
    }
    root
}

pub(super) fn supported_report_set(
    snapshot: &DavCapabilitySnapshot,
    requested: &DavRequestedProperty,
) -> DavXmlElement {
    let mut root = dav_property_name_element(requested);
    // RFC 3253 §3.1.5: only the reports the resource supports, which the snapshot's REPORT gate
    // decides; a package descriptor lists every report the package can define.
    for package in snapshot.extensions().iter() {
        for report in package
            .descriptor()
            .reports
            .iter()
            .filter(|report| snapshot.supports_report(**report))
        {
            let mut supported = dav_element("supported-report");
            let mut report_element = dav_element("report");
            report_element
                .children
                .push(DavXmlNode::Element(dav_element(report.local_name())));
            supported.children.push(DavXmlNode::Element(report_element));
            root.children.push(DavXmlNode::Element(supported));
        }
    }
    root
}

pub(super) fn supported_query_grammar_set(
    snapshot: &DavCapabilitySnapshot,
    requested: &DavRequestedProperty,
) -> DavXmlElement {
    let mut root = dav_property_name_element(requested);
    for grammar in snapshot.declaration().search.grammars {
        let mut supported = dav_element("supported-query-grammar");
        let mut grammar_element = dav_element("grammar");
        let mut grammar_type = DavXmlElement::new(grammar.xml_local_name);
        if !grammar.xml_namespace.is_empty() {
            grammar_type.namespace = Some(grammar.xml_namespace.to_owned());
        }
        grammar_element
            .children
            .push(DavXmlNode::Element(grammar_type));
        supported
            .children
            .push(DavXmlNode::Element(grammar_element));
        root.children.push(DavXmlNode::Element(supported));
    }
    root
}

pub(super) fn resource_type_element(
    snapshot: &DavCapabilitySnapshot,
    requested: &DavRequestedProperty,
) -> Option<DavXmlElement> {
    let mut root = dav_property_name_element(requested);
    let child = match snapshot.declaration().resource {
        DavResourceState::Unmapped
        | DavResourceState::File
        | DavResourceState::AddMemberEndpoint => None,
        DavResourceState::Collection | DavResourceState::MountRoot => Some("collection"),
        DavResourceState::Principal => Some("principal"),
        DavResourceState::RedirectReference => Some("redirectref"),
    };
    if let Some(child) = child {
        root.children.push(DavXmlNode::Element(dav_element(child)));
    }
    (snapshot.declaration().resource != DavResourceState::Unmapped).then_some(root)
}

pub(super) fn required_uri_text(
    value: Option<&str>,
    property: DavLiveProperty,
    requested: &DavRequestedProperty,
) -> Result<DavXmlElement, DavLivePropertyError> {
    let value = value.ok_or(DavLivePropertyError::MissingRequiredValue { property })?;
    validate_absolute_uri(value, property)?;
    Ok(dav_property_text_element(requested, value))
}

pub(super) fn required_href_element(
    value: Option<&str>,
    property: DavLiveProperty,
    requested: &DavRequestedProperty,
) -> Result<DavXmlElement, DavLivePropertyError> {
    let value = value.ok_or(DavLivePropertyError::MissingRequiredValue { property })?;
    validate_add_member_uri(value, property)?;
    Ok(dav_property_child_element(
        requested,
        crate::wire::xml::response::dav_text_element("href", value),
    ))
}

pub(super) fn current_principal_element(
    value: Option<DavCurrentPrincipal<'_>>,
    requested: &DavRequestedProperty,
) -> Result<DavXmlElement, DavLivePropertyError> {
    let value = value.ok_or(DavLivePropertyError::MissingRequiredValue {
        property: DavLiveProperty::CurrentUserPrincipal,
    })?;
    let child = match value {
        DavCurrentPrincipal::Href(href) => {
            validate_current_principal_url(href)?;
            crate::wire::xml::response::dav_text_element("href", href)
        }
        DavCurrentPrincipal::Unauthenticated => dav_element("unauthenticated"),
    };
    Ok(dav_property_child_element(requested, child))
}

fn validate_absolute_uri(
    value: &str,
    property: DavLiveProperty,
) -> Result<(), DavLivePropertyError> {
    if uri_matches_policy(value, UriValidationPolicy::ABSOLUTE) {
        Ok(())
    } else {
        Err(DavLivePropertyError::InvalidRepresentation { property })
    }
}

fn validate_current_principal_url(value: &str) -> Result<(), DavLivePropertyError> {
    let valid = uri_matches_policy(value, UriValidationPolicy::HTTP_ABSOLUTE);
    if valid {
        Ok(())
    } else {
        Err(DavLivePropertyError::InvalidRepresentation {
            property: DavLiveProperty::CurrentUserPrincipal,
        })
    }
}

fn validate_add_member_uri(
    value: &str,
    property: DavLiveProperty,
) -> Result<(), DavLivePropertyError> {
    let valid = uri_matches_policy(value, UriValidationPolicy::HTTP_OR_ABSOLUTE_PATH);
    if valid {
        Ok(())
    } else {
        Err(DavLivePropertyError::InvalidRepresentation { property })
    }
}

#[derive(Clone, Copy)]
enum UriSchemePolicy {
    Any,
    HttpOrHttps,
}

#[derive(Clone, Copy)]
struct UriValidationPolicy {
    schemes: UriSchemePolicy,
    allow_path_absolute: bool,
}

impl UriValidationPolicy {
    const ABSOLUTE: Self = Self {
        schemes: UriSchemePolicy::Any,
        allow_path_absolute: false,
    };
    const HTTP_ABSOLUTE: Self = Self {
        schemes: UriSchemePolicy::HttpOrHttps,
        allow_path_absolute: false,
    };
    const HTTP_OR_ABSOLUTE_PATH: Self = Self {
        schemes: UriSchemePolicy::HttpOrHttps,
        allow_path_absolute: true,
    };
}

fn uri_matches_policy(value: &str, policy: UriValidationPolicy) -> bool {
    if value.trim() != value {
        return false;
    }
    if policy.allow_path_absolute && value.starts_with('/') && !value.starts_with("//") {
        return value
            .parse::<http::Uri>()
            .is_ok_and(|uri| uri.scheme().is_none() && uri.authority().is_none());
    }
    match policy.schemes {
        UriSchemePolicy::Any => parse_url(value, "WebDAV live property").is_ok(),
        UriSchemePolicy::HttpOrHttps => value.parse::<http::Uri>().is_ok_and(|uri| {
            uri.scheme_str().is_some_and(|scheme| {
                scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
            }) && uri.authority().is_some()
        }),
    }
}

pub(super) fn relexicalize(
    mut element: DavXmlElement,
    requested: &DavRequestedProperty,
) -> DavXmlElement {
    element.name.clone_from(&requested.name);
    element.prefix.clone_from(&requested.prefix);
    element.namespace.clone_from(&requested.namespace);
    let inherited = std::mem::take(&mut element.namespaces);
    for (prefix, namespace) in inherited {
        if prefix != "xml" && subtree_uses_prefix(&element, &prefix) {
            element.namespaces.insert(prefix, namespace);
        }
    }
    if let Some(namespace) = &element.namespace {
        element.namespaces.insert(
            element.prefix.clone().unwrap_or_default(),
            namespace.clone(),
        );
    }
    element
}

fn subtree_uses_prefix(element: &DavXmlElement, prefix: &str) -> bool {
    element.prefix.as_deref() == Some(prefix)
        || element.attributes.keys().any(|attribute| {
            attribute
                .split_once(':')
                .is_some_and(|(attribute_prefix, _)| attribute_prefix == prefix)
        })
        || element.children.iter().any(|child| match child {
            DavXmlNode::Element(child) => subtree_uses_prefix(child, prefix),
            // A fragment declares every prefix it uses.
            DavXmlNode::Text(_) | DavXmlNode::Fragment(_) => false,
        })
}
