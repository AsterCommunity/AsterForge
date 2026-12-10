//! Contract tests for property models:
//! dead and live property lookup, filtering, and backend interaction.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aster_forge_webdav::{
    discovery::capability::{
        DavCapabilityDeclaration, DavCapabilitySnapshot, DavLockingCapability, DavResourceState,
        DavSearchCapabilities, DavSearchGrammar, plan_capabilities,
    },
    discovery::extension::{DavExtensionPackage, DavExtensionSet, DavLiveProperty, DavReportType},
    methods::property::{
        DavCurrentPrincipal, DavLivePropertyError, DavLivePropertyEvaluationError,
        DavLivePropertyMetadata, DavLivePropertyProvider, DavLivePropertyRequirements,
        DavLivePropertyValueSnapshot, DavQuotaSnapshot, build_live_propfind_item,
        build_live_propfind_item_with_provider, build_proppatch_item, format_creation_date,
        is_protected_live_property, live_property_requirements, plan_atomic_proppatch,
        property_multistatus_response, propfind_finite_depth_response, propfind_request_label,
        propfind_xml_error_response, proppatch_xml_error_response,
    },
    ports::backend::{DavBackendError, DavBackendErrorKind, DavLockScope, DavProp},
    wire::headers::DavTreeDepth,
    wire::request::{DavMethod, DavMethodSet},
    wire::response::DavResponseBody,
    wire::xml::response::{dav_property_name_element, dav_property_text_element},
    wire::xml::{
        DavPropertyElement, DavPropfindRequest, DavRequestedProperty, DavXmlElement, DavXmlError,
        DavXmlNode,
    },
};
use http::StatusCode;

#[path = "support/memory.rs"]
#[expect(
    dead_code,
    reason = "the shared backend serves the protocol suites; this one names its write port"
)]
mod memory;
#[path = "support/profile.rs"]
mod profile;
use profile::Unlimited;

static LIVE_SEARCH_GRAMMARS: [DavSearchGrammar; 2] = [
    DavSearchGrammar::BASICSEARCH,
    DavSearchGrammar::new(
        "https://example.test/custom-query",
        "https://example.test/search/xml",
        "custom-query",
    ),
];

fn property(name: &str, namespace: Option<&str>, prefix: Option<&str>) -> DavRequestedProperty {
    DavRequestedProperty {
        name: name.to_owned(),
        namespace: namespace.map(str::to_owned),
        prefix: prefix.map(str::to_owned),
    }
}

fn dav_property(name: &str) -> DavRequestedProperty {
    property(name, Some("DAV:"), Some("D"))
}

fn live_snapshot() -> DavCapabilitySnapshot {
    let mut declaration = DavCapabilityDeclaration::new(
        DavResourceState::Collection,
        DavMethodSet::from_methods(&[
            DavMethod::Options,
            DavMethod::Propfind,
            DavMethod::Report,
            DavMethod::Search,
        ]),
    );
    declaration.compliance.class1 = true;
    declaration.extensions = DavExtensionSet::from_packages(&[
        DavExtensionPackage::VersionControl,
        DavExtensionPackage::Search,
        DavExtensionPackage::Quota,
        DavExtensionPackage::CollectionSync,
        DavExtensionPackage::CurrentPrincipal,
        DavExtensionPackage::AddMember,
        DavExtensionPackage::Prefer,
    ]);
    declaration.versioning = aster_forge_webdav::discovery::capability::DavVersioningCapabilities {
        state: aster_forge_webdav::discovery::capability::DavVersioningState::CheckedIn,
        ..aster_forge_webdav::discovery::capability::DavVersioningCapabilities::default()
    };
    declaration.search = DavSearchCapabilities {
        grammars: &LIVE_SEARCH_GRAMMARS,
    };
    plan_capabilities::<Unlimited>(declaration).expect("live-property capability snapshot")
}

#[derive(Debug, Clone)]
struct Values {
    display_name: String,
    content_type: String,
    etag: String,
    quota: Option<DavQuotaSnapshot>,
    current_principal: Option<String>,
    unauthenticated: bool,
    sync_token: Option<String>,
    add_member: Option<String>,
    extensions: Vec<(DavLiveProperty, DavXmlElement)>,
    dead: Vec<DavProp>,
}

impl Default for Values {
    fn default() -> Self {
        Self {
            display_name: "documents".to_owned(),
            content_type: "httpd/unix-directory".to_owned(),
            etag: "\"collection-v1\"".to_owned(),
            quota: Some(DavQuotaSnapshot {
                used_bytes: 400,
                available_bytes: Some(600),
            }),
            current_principal: Some("https://dav.example/principals/users/alice".to_owned()),
            unauthenticated: false,
            sync_token: Some("https://dav.example/sync/42".to_owned()),
            add_member: Some("/documents;add-member/".to_owned()),
            extensions: vec![(
                DavLiveProperty::Comment,
                dav_property_text_element(&dav_property("comment"), "project files"),
            )],
            dead: vec![DavProp {
                name: "color".to_owned(),
                prefix: Some("x".to_owned()),
                namespace: Some("urn:test".to_owned()),
                xml: Some(br#"<x:color xmlns:x="urn:test">blue</x:color>"#.to_vec()),
            }],
        }
    }
}

impl DavLivePropertyValueSnapshot for Values {
    fn metadata(&self) -> DavLivePropertyMetadata<'_> {
        DavLivePropertyMetadata {
            creation_date: Some(UNIX_EPOCH + Duration::from_secs(784_111_777)),
            display_name: Some(&self.display_name),
            content_language: None,
            content_length: None,
            content_type: Some(&self.content_type),
            etag: Some(&self.etag),
            last_modified: Some(UNIX_EPOCH + Duration::from_secs(784_111_777)),
        }
    }

    fn dead_properties(&self) -> &[DavProp] {
        &self.dead
    }

    fn quota(&self) -> Option<DavQuotaSnapshot> {
        self.quota
    }

    fn current_principal(&self) -> Option<DavCurrentPrincipal<'_>> {
        if self.unauthenticated {
            Some(DavCurrentPrincipal::Unauthenticated)
        } else {
            self.current_principal
                .as_deref()
                .map(DavCurrentPrincipal::Href)
        }
    }

    fn sync_token(&self) -> Option<&str> {
        self.sync_token.as_deref()
    }

    fn add_member_href(&self) -> Option<&str> {
        self.add_member.as_deref()
    }

    fn extension_value(&self, property: DavLiveProperty) -> Option<&DavXmlElement> {
        self.extensions
            .iter()
            .find_map(|(candidate, value)| (*candidate == property).then_some(value))
    }
}

struct DefaultValues;

impl DavLivePropertyValueSnapshot for DefaultValues {}

fn snapshot_for(
    resource: DavResourceState,
    packages: &[DavExtensionPackage],
) -> DavCapabilitySnapshot {
    let mut declaration = DavCapabilityDeclaration::new(
        resource,
        DavMethodSet::from_methods(&[DavMethod::Options, DavMethod::Propfind]),
    );
    declaration.compliance.class1 = true;
    declaration.extensions = DavExtensionSet::from_packages(packages);
    if declaration
        .extensions
        .contains(DavExtensionPackage::VersionControl)
    {
        declaration.versioning =
            aster_forge_webdav::discovery::capability::DavVersioningCapabilities {
                state: aster_forge_webdav::discovery::capability::DavVersioningState::CheckedIn,
                ..aster_forge_webdav::discovery::capability::DavVersioningCapabilities::default()
            };
    }
    if declaration.extensions.contains(DavExtensionPackage::Search) {
        declaration.search = DavSearchCapabilities {
            grammars: &[DavSearchGrammar::BASICSEARCH],
        };
    }
    plan_capabilities::<Unlimited>(declaration).expect("property snapshot")
}

fn property_names(
    item: &aster_forge_webdav::wire::xml::response::DavMultiStatusItem,
    status: u16,
) -> Vec<&str> {
    item.propstats
        .iter()
        .find(|group| group.status == status)
        .map(|group| {
            group
                .properties
                .iter()
                .map(DavPropertyElement::name)
                .collect()
        })
        .unwrap_or_default()
}

fn property_element<'a>(
    item: &'a aster_forge_webdav::wire::xml::response::DavMultiStatusItem,
    status: u16,
    name: &str,
) -> &'a DavXmlElement {
    item.propstats
        .iter()
        .find(|group| group.status == status)
        .and_then(|group| {
            group.properties.iter().find_map(|property| match property {
                DavPropertyElement::Element(element) if element.name == name => Some(element),
                _ => None,
            })
        })
        .expect("property element")
}

#[path = "property/advertised.rs"]
mod advertised;
#[path = "property/boundaries.rs"]
mod boundaries;
#[path = "property/discovery.rs"]
mod discovery;
#[path = "property/propfind.rs"]
mod propfind;
#[path = "property/propname.rs"]
mod propname;
#[path = "property/values.rs"]
mod values;
