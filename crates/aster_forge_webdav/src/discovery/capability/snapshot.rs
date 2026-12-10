//! The validated capability snapshot and the planner that builds it.

use http::HeaderValue;

use crate::discovery::extension::{
    DavExtensionBodyKind, DavExtensionPackage, DavExtensionSet, DavLiveProperty, DavPreferenceSet,
    DavReportType, extension_body_kind,
};
use crate::wire::request::{DavBodyPolicy, DavMethod, DavMethodSet};

use super::error::{DavCapabilityPlanError, DavMethodGateError};
use super::validate::{
    extension_methods_for_declaration, header_value, render_dasl_header, render_dav_header,
    render_patch_formats, validate_base_methods, validate_compliance, validate_extension_methods,
    validate_extensions, validate_writes, versioning_live_property, versioning_report,
};
use super::{
    DavCapabilityDeclaration, DavPatchCapability, DavPatchFormat, DavPrivateUpdateRangeCapability,
    DavResourceState, DavWriteCapabilities,
};

/// Immutable capability state consumed by discovery, dispatch and property planning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavCapabilitySnapshot {
    declaration: DavCapabilityDeclaration,
    supported_methods: DavMethodSet,
    dispatch_methods: DavMethodSet,
    live_properties: DavLivePropertySet,
    reports: DavReportSet,
    preferences: DavPreferenceSet,
    allow: HeaderValue,
    dav: Option<HeaderValue>,
    dasl: Option<HeaderValue>,
    accept_patch: Option<HeaderValue>,
    ms_author_via: bool,
}

impl DavCapabilitySnapshot {
    /// Returns the validated declaration the snapshot was planned from.
    #[must_use]
    pub fn declaration(&self) -> &DavCapabilityDeclaration {
        &self.declaration
    }

    /// Returns the methods allowed for this principal and target, the declaration's method set.
    /// `Allow` renders this set.
    #[must_use]
    pub const fn methods(&self) -> DavMethodSet {
        self.declaration.methods
    }

    /// Returns the methods the target supports: the allowed [`methods`](Self::methods) plus
    /// every method the advertised extension packages define for this resource and versioning
    /// state, whether or not this principal may use it. `DAV:supported-method-set` renders this
    /// set (RFC 3253 §3.1.3).
    #[must_use]
    pub const fn supported_methods(&self) -> DavMethodSet {
        self.supported_methods
    }

    /// Returns whether the method is allowed for this principal and target.
    #[must_use]
    pub const fn allows(&self, method: DavMethod) -> bool {
        self.methods().contains(method)
    }

    /// Returns whether [`supported_methods`](Self::supported_methods) contains the method.
    #[must_use]
    pub const fn supports(&self, method: DavMethod) -> bool {
        self.supported_methods.contains(method)
    }

    /// Returns whether the protocol engine dispatches this method: the allowed
    /// [`methods`](Self::methods), plus GET, HEAD, DELETE, COPY, MOVE, PROPFIND and PROPPATCH on
    /// an unmapped target, so their handlers can answer 404 without `Allow` advertising them.
    #[must_use]
    pub const fn dispatches(&self, method: DavMethod) -> bool {
        self.dispatch_methods.contains(method)
    }

    /// Returns the RFC extension packages advertised for this target.
    #[must_use]
    pub const fn extensions(&self) -> DavExtensionSet {
        self.declaration.extensions
    }

    /// Returns whether an RFC extension package is advertised.
    #[must_use]
    pub const fn supports_extension(&self, package: DavExtensionPackage) -> bool {
        self.extensions().contains(package)
    }

    /// Returns whether a live property is advertised for this target.
    #[must_use]
    pub const fn supports_live_property(&self, property: DavLiveProperty) -> bool {
        self.live_properties.contains(property)
    }

    /// Returns whether a REPORT type is advertised for this target.
    #[must_use]
    pub const fn supports_report(&self, report: DavReportType) -> bool {
        self.reports.contains(report)
    }

    /// Returns the RFC 8144 preferences understood for this target.
    #[must_use]
    pub const fn preferences(&self) -> DavPreferenceSet {
        self.preferences
    }

    /// Returns the rendered `Allow` header value for discovery responses.
    #[must_use]
    pub fn allow_header(&self) -> &HeaderValue {
        &self.allow
    }

    /// Returns the rendered `DAV` header value, when any compliance class is advertised.
    #[must_use]
    pub fn dav_header(&self) -> Option<&HeaderValue> {
        self.dav.as_ref()
    }

    /// Returns the rendered `DASL` header value, when SEARCH grammars are declared.
    #[must_use]
    pub fn dasl_header(&self) -> Option<&HeaderValue> {
        self.dasl.as_ref()
    }

    /// Returns the rendered `Accept-Patch` header value, when patch formats are declared.
    #[must_use]
    pub fn accept_patch_header(&self) -> Option<&HeaderValue> {
        self.accept_patch.as_ref()
    }

    /// Returns the mutation capabilities negotiated for this target.
    #[must_use]
    pub const fn writes(&self) -> DavWriteCapabilities {
        self.declaration.writes
    }

    pub(crate) const fn patch_formats(&self) -> Option<&'static [DavPatchFormat]> {
        match self.declaration.writes.patch {
            DavPatchCapability::Disabled => None,
            DavPatchCapability::Formats(formats) => Some(formats),
        }
    }

    /// Returns whether `MS-Author-Via` may be advertised for compatibility.
    #[must_use]
    pub const fn has_ms_author_via(&self) -> bool {
        self.ms_author_via
    }

    /// Selects body handling from the same snapshot used by dispatch and discovery.
    ///
    /// # Errors
    ///
    /// Returns [`DavMethodGateError`] when the capability snapshot does not dispatch the method.
    pub fn body_policy(
        &self,
        method: DavMethod,
        xml_limit: usize,
    ) -> Result<Option<DavBodyPolicy>, DavMethodGateError> {
        if !self.dispatches(method) {
            return Err(DavMethodGateError::MethodNotAllowed);
        }
        let extension_kind = || {
            extension_body_kind(
                self.declaration.extensions,
                self.declaration.resource,
                method,
            )
        };
        Ok(match method {
            DavMethod::Patch => None,
            DavMethod::Mkcol => Some(extension_kind().map_or(DavBodyPolicy::Empty, |kind| {
                extension_body_policy(kind, xml_limit)
            })),
            DavMethod::Options
            | DavMethod::Delete
            | DavMethod::Copy
            | DavMethod::Move
            | DavMethod::Unlock => Some(DavBodyPolicy::Empty),
            DavMethod::Propfind | DavMethod::Proppatch | DavMethod::Lock => {
                Some(DavBodyPolicy::BoundedXml { maximum: xml_limit })
            }
            DavMethod::Post => Some(extension_kind().map_or(DavBodyPolicy::Stream, |kind| {
                extension_body_policy(kind, xml_limit)
            })),
            DavMethod::Put => Some(DavBodyPolicy::Stream),
            DavMethod::Get | DavMethod::Head => Some(DavBodyPolicy::Unused),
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
            | DavMethod::Rebind => {
                extension_kind().map(|kind| extension_body_policy(kind, xml_limit))
            }
        })
    }
}

/// Builds and validates a capability snapshot from product-owned runtime facts.
///
/// # Errors
///
/// Returns [`DavCapabilityPlanError`] when the declaration violates capability rules.
pub fn plan_capabilities(
    mut declaration: DavCapabilityDeclaration,
) -> Result<DavCapabilitySnapshot, DavCapabilityPlanError> {
    validate_base_methods(&mut declaration)?;
    validate_compliance(&declaration)?;
    validate_extensions(&declaration)?;
    validate_extension_methods(&declaration)?;
    validate_writes(&declaration)?;

    let package_methods = extension_methods_for_declaration(&declaration);
    let supported_methods = declaration.methods.union(package_methods);
    let dispatch_methods = declaration
        .methods
        .union(unmapped_dispatch_methods(declaration.resource));
    let allow = header_value(&declaration.methods.render())?;
    let dav = render_dav_header(&declaration)?;
    let dasl = render_dasl_header(&declaration)?;
    // RFC 5789 §3.1: `Accept-Patch` lists every patch document format the resource accepts,
    // the sabre/dav partial update among them.
    let mut accepted = match declaration.writes.patch {
        DavPatchCapability::Disabled => String::new(),
        DavPatchCapability::Formats(formats) => render_patch_formats(formats),
    };
    if declaration.writes.private_update_range != DavPrivateUpdateRangeCapability::Disabled {
        if !accepted.is_empty() {
            accepted.push_str(", ");
        }
        accepted.push_str(crate::methods::patch::SABREDAV_PARTIAL_UPDATE);
    }
    let accept_patch = if accepted.is_empty() {
        None
    } else {
        Some(header_value(&accepted)?)
    };
    let mut live_properties = DavLivePropertySet::empty();
    let mut reports = DavReportSet::empty();
    let mut preferences = DavPreferenceSet::empty();
    for package in declaration.extensions.iter() {
        let descriptor = package.descriptor();
        for property in descriptor.live_properties {
            if package != DavExtensionPackage::VersionControl
                || versioning_live_property(declaration.versioning.state, *property)
            {
                live_properties.insert(*property);
            }
        }
        for report in descriptor.reports {
            if package != DavExtensionPackage::VersionControl
                || versioning_report(declaration.versioning.state, *report)
            {
                reports.insert(*report);
            }
        }
        preferences = preferences.union(descriptor.preferences);
    }
    let ms_author_via = declaration.compatibility.ms_author_via;
    Ok(DavCapabilitySnapshot {
        declaration,
        supported_methods,
        dispatch_methods,
        live_properties,
        reports,
        preferences,
        allow,
        dav,
        dasl,
        accept_patch,
        ms_author_via,
    })
}

const fn unmapped_dispatch_methods(resource: DavResourceState) -> DavMethodSet {
    if matches!(resource, DavResourceState::Unmapped) {
        DavMethodSet::from_methods(&[
            DavMethod::Get,
            DavMethod::Head,
            DavMethod::Delete,
            DavMethod::Copy,
            DavMethod::Move,
            DavMethod::Propfind,
            DavMethod::Proppatch,
        ])
    } else {
        DavMethodSet::empty()
    }
}

const LIVE_PROPERTY_SET_WORDS: usize = 2;
const LIVE_PROPERTY_SET_CAPACITY: usize = LIVE_PROPERTY_SET_WORDS * u64::BITS as usize;
const REPORT_SET_CAPACITY: usize = u16::BITS as usize;

const _: () = assert!(DavLiveProperty::COUNT <= LIVE_PROPERTY_SET_CAPACITY);
const _: () = assert!(DavReportType::COUNT <= REPORT_SET_CAPACITY);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct DavLivePropertySet([u64; LIVE_PROPERTY_SET_WORDS]);

impl DavLivePropertySet {
    const fn empty() -> Self {
        Self([0; LIVE_PROPERTY_SET_WORDS])
    }

    fn insert(&mut self, property: DavLiveProperty) {
        let index = property.index();
        self.0[index / 64] |= 1u64 << (index % 64);
    }

    const fn contains(self, property: DavLiveProperty) -> bool {
        let index = property.index();
        self.0[index / 64] & (1u64 << (index % 64)) != 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct DavReportSet(u16);

impl DavReportSet {
    const fn empty() -> Self {
        Self(0)
    }

    fn insert(&mut self, report: DavReportType) {
        self.0 |= 1u16 << report.index();
    }

    const fn contains(self, report: DavReportType) -> bool {
        self.0 & (1u16 << report.index()) != 0
    }
}

const fn extension_body_policy(kind: DavExtensionBodyKind, xml_limit: usize) -> DavBodyPolicy {
    match kind {
        DavExtensionBodyKind::Xml => DavBodyPolicy::BoundedXml { maximum: xml_limit },
        DavExtensionBodyKind::Stream => DavBodyPolicy::Stream,
    }
}
