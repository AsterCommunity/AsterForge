//! Resource-aware `WebDAV` capability declarations and validated discovery snapshots.

use crate::discovery::extension::DavExtensionSet;
use crate::path::DavPath;
use crate::wire::request::DavMethodSet;

mod error;
mod profile;
mod snapshot;
mod validate;

pub use error::{DavCapabilityEvaluationError, DavCapabilityPlanError, DavMethodGateError};
pub use profile::{
    DavAccessControlExtension, DavAccessControlSupport, DavActivityExtension, DavActivitySupport,
    DavAddMemberExtension, DavAddMemberSupport, DavBaselineExtension, DavBaselineSupport,
    DavBindingsExtension, DavBindingsSupport, DavCapabilityProfile, DavCapabilityProvider,
    DavCheckoutInPlaceExtension, DavCheckoutInPlaceSupport, DavClass1Profile, DavClass1Support,
    DavClass2And3Profile, DavClass2Profile, DavClass2Support, DavClass3Profile, DavClass3Support,
    DavCollectionSyncExtension, DavCollectionSyncSupport, DavCurrentPrincipalExtension,
    DavCurrentPrincipalSupport, DavExtendedMkcolExtension, DavExtendedMkcolSupport,
    DavExtensionMarker, DavLabelExtension, DavLabelSupport, DavMergeExtension, DavMergeSupport,
    DavNonDavProfile, DavOrderedCollectionsExtension, DavOrderedCollectionsSupport,
    DavPartialPutSupport, DavPatchSupport, DavPreferExtension, DavPreferSupport,
    DavPrivateUpdateRangeSupport, DavQuotaExtension, DavQuotaSupport,
    DavRedirectReferencesExtension, DavRedirectReferencesSupport, DavSearchExtension,
    DavSearchSupport, DavUpdateExtension, DavUpdateSupport, DavVersionControlExtension,
    DavVersionControlSupport, DavVersionControlledCollectionExtension,
    DavVersionControlledCollectionSupport, DavVersionHistoryExtension, DavVersionHistorySupport,
    DavWithExtension, DavWithPartialPut, DavWithPatch, DavWithPrivateUpdateRange,
    DavWorkingResourceExtension, DavWorkingResourceSupport, DavWorkspaceExtension,
    DavWorkspaceSupport, plan_capabilities_with_provider,
};
pub use snapshot::{DavCapabilitySnapshot, plan_capabilities};

/// Resource state visible to the capability planner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DavResourceState {
    /// No resource exists at the target path.
    Unmapped,
    /// An ordinary non-collection resource.
    File,
    /// A collection that can contain child resources.
    Collection,
    /// The root of another `WebDAV` mount reached through a parent collection.
    MountRoot,
    /// An RFC 3744 principal resource.
    Principal,
    /// An RFC 4437 redirect reference whose representation lives elsewhere.
    RedirectReference,
    /// An RFC 5995 add-member endpoint that only receives new members.
    AddMemberEndpoint,
}

/// Product-neutral RFC 3253 state of a request target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DavVersioningState {
    /// The target does not expose the core version-control package.
    #[default]
    Unsupported,
    /// An ordinary resource that can be placed under version control.
    Versionable,
    /// A version-controlled resource whose current version is checked in.
    CheckedIn,
    /// A version-controlled resource whose current version is checked out.
    CheckedOut,
    /// An immutable version resource.
    Version,
}

/// Automatic side effects selected by a product for checked-in resources.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DavAutoVersion {
    /// Mutation requires an explicitly checked-out resource.
    #[default]
    None,
    /// Automatically check out before mutation and check in after it succeeds.
    CheckoutCheckin,
    /// Check out before mutation, then check in unless the resource is write-locked.
    CheckoutUnlockedCheckin,
    /// Automatically check out before mutation and leave the resource checked out.
    Checkout,
    /// Automatically check out only when the checked-in resource is write-locked.
    LockedCheckout,
}

/// RFC 3253 facts projected by the product capability provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct DavVersioningCapabilities {
    /// RFC 3253 state of the request target.
    pub state: DavVersioningState,
    /// Automatic versioning side effects selected for checked-in resources.
    pub auto_version: DavAutoVersion,
    /// Whether the current target is protected by an active DAV write lock.
    pub write_locked: bool,
    /// Whether the current checkout is associated with a write lock after automatic checkout.
    pub auto_checkout_lock: bool,
    /// Whether this server permits DELETE of immutable version resources.
    pub allow_version_delete: bool,
}

/// Request target supplied to a capability provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavCapabilityTarget {
    /// Mount-relative canonical path of the request target.
    pub path: DavPath,
    /// Whether the target is the mount root rather than a resource below it.
    pub is_mount_root: bool,
}

impl DavCapabilityTarget {
    /// Creates a target from its canonical path and mount-root flag.
    #[must_use]
    pub fn new(path: DavPath, is_mount_root: bool) -> Self {
        Self {
            path,
            is_mount_root,
        }
    }
}

/// Request context that can affect a product's capability projection.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DavCapabilityContext {
    /// Authenticated principal name, when the product has resolved one.
    pub principal: Option<String>,
}

/// Locking compliance advertised for a resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavLockingCapability {
    /// No locking compliance class is advertised for this resource.
    Disabled,
    /// RFC 4918 class 2 write locking is advertised.
    Class2,
}

/// Optional non-standard compatibility signals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DavCompatibilityCapabilities {
    /// Whether the non-standard `MS-Author-Via` header may be advertised.
    pub ms_author_via: bool,
}

/// Conditional request policy required before a partial write can execute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavWritePrecondition {
    /// No conditional request is enforced before the write.
    Optional,
    /// The write requires a strong `If-Match` entity-tag precondition.
    RequireStrongIfMatch,
}

/// RFC 9110 partial PUT support negotiated by private agreement with the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DavPartialPutCapability {
    /// Byte-range partial PUT is not accepted.
    #[default]
    Disabled,
    /// RFC 9110 byte-range partial PUT using `Content-Range`.
    ContentRangeBytes {
        /// Precondition policy enforced before a range is applied.
        precondition: DavWritePrecondition,
    },
}

/// Body handling selected by one RFC 5789 patch document format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavPatchBodyPolicy {
    /// Buffer the patch document up to a static byte maximum before parsing.
    Bounded {
        /// Maximum accepted patch document size in bytes.
        maximum: usize,
    },
    /// Stream the patch document to its parser without buffering a complete body.
    Stream,
}

/// One statically declared RFC 5789 patch document format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DavPatchFormat {
    /// Complete media type. Parameters participate in exact matching and duplicate detection.
    pub media_type: &'static str,
    /// Body handling applied when a request selects this format.
    pub body_policy: DavPatchBodyPolicy,
    /// Precondition policy enforced before the patch is applied.
    pub precondition: DavWritePrecondition,
}

/// Product-declared RFC 5789 PATCH formats for one resource.
///
/// Only [`Self::Disabled`] plans: a declaration with [`Self::Formats`] is refused with
/// [`DavCapabilityPlanError::PatchFormatsWithoutPort`] until the `DavPatchSystem` port applies them
/// (`AsterForge#631`, 0.1.0-beta.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DavPatchCapability {
    /// RFC 5789 PATCH is not supported for this resource.
    #[default]
    Disabled,
    /// PATCH is supported with the listed static document formats.
    Formats(&'static [DavPatchFormat]),
}

/// The sabre/dav partial update: PATCH with `Content-Type: application/x-sabredav-partialupdate`
/// and an `X-Update-Range` header, run by [`crate::methods::patch::patch`].
///
/// Not an RFC: its only specification is the sabre/dav documentation, "HTTP PATCH support"
/// (<https://sabre.io/dav/http-patch/>). Declaring it requires PATCH among the methods; the
/// snapshot then lists the media type in `Accept-Patch` and `sabredav-partialupdate` in `DAV`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DavPrivateUpdateRangeCapability {
    /// Private range updates are not accepted.
    #[default]
    Disabled,
    /// `X-Update-Range` partial updates, as sabre/dav defines them.
    XUpdateRange {
        /// Precondition policy enforced before a range is applied.
        precondition: DavWritePrecondition,
    },
}

/// Mutation capabilities deliberately separate from ordinary replacement PUT.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DavWriteCapabilities {
    /// Negotiated byte-range partial PUT policy.
    pub partial_put: DavPartialPutCapability,
    /// Negotiated RFC 5789 PATCH document formats.
    pub patch: DavPatchCapability,
    /// Negotiated private range-update surface.
    pub private_update_range: DavPrivateUpdateRangeCapability,
}

/// RFC 4918 compliance classes represented by a runtime declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DavComplianceClasses {
    /// RFC 4918 class 1 is advertised for this resource.
    pub class1: bool,
    /// RFC 4918 class 3 requires class 1 and does not imply class 2 locking.
    pub class3: bool,
}

/// Resource-aware RFC 5323 query grammar discovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DavSearchCapabilities {
    /// Static grammar descriptors; SEARCH requires [`DavSearchGrammar::BASICSEARCH`].
    pub grammars: &'static [DavSearchGrammar],
}

/// One RFC 5323 query grammar's HTTP identifier and XML element type.
///
/// RFC 5323 explicitly states that the DASL coded-URL does not necessarily correspond to the XML
/// element namespace and local name. Keeping all three fields prevents discovery responses from
/// guessing an XML `QName` from a URI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DavSearchGrammar {
    /// Absolute-URI rendered inside angle brackets in the `DASL` response header.
    pub coded_url: &'static str,
    /// Namespace URI reference of the grammar element; an empty string means no namespace.
    pub xml_namespace: &'static str,
    /// XML local name of the grammar element.
    pub xml_local_name: &'static str,
}

impl DavSearchGrammar {
    /// Mandatory RFC 5323 basic search grammar.
    pub const BASICSEARCH: Self = Self {
        coded_url: "DAV:basicsearch",
        xml_namespace: "DAV:",
        xml_local_name: "basicsearch",
    };

    /// Declares a static SEARCH grammar without a runtime registry or per-request allocation.
    #[must_use]
    pub const fn new(
        coded_url: &'static str,
        xml_namespace: &'static str,
        xml_local_name: &'static str,
    ) -> Self {
        Self {
            coded_url,
            xml_namespace,
            xml_local_name,
        }
    }
}

/// Product-owned facts projected for one target and request context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavCapabilityDeclaration {
    /// Resource state of the request target.
    pub resource: DavResourceState,
    /// RFC 3253 facts projected for the request target.
    pub versioning: DavVersioningCapabilities,
    /// Methods allowed for this principal and target. The advertised packages' own methods are not
    /// added here; the snapshot derives them into `supported_methods`.
    pub methods: DavMethodSet,
    /// Locking compliance advertised for the target.
    pub locking: DavLockingCapability,
    /// RFC extension packages enabled for the target.
    pub extensions: DavExtensionSet,
    /// RFC 5323 SEARCH grammar discovery facts.
    pub search: DavSearchCapabilities,
    /// Optional non-standard compatibility signals.
    pub compatibility: DavCompatibilityCapabilities,
    /// Mutation capabilities beyond ordinary replacement PUT.
    pub writes: DavWriteCapabilities,
    /// RFC 4918 compliance classes advertised for the target.
    pub compliance: DavComplianceClasses,
}

impl DavCapabilityDeclaration {
    /// Creates a minimal declaration without locking, extensions, versioning, or write features.
    #[must_use]
    pub const fn new(resource: DavResourceState, methods: DavMethodSet) -> Self {
        Self {
            resource,
            versioning: DavVersioningCapabilities {
                state: DavVersioningState::Unsupported,
                auto_version: DavAutoVersion::None,
                write_locked: false,
                auto_checkout_lock: false,
                allow_version_delete: false,
            },
            methods,
            locking: DavLockingCapability::Disabled,
            extensions: DavExtensionSet::empty(),
            search: DavSearchCapabilities { grammars: &[] },
            compatibility: DavCompatibilityCapabilities {
                ms_author_via: false,
            },
            writes: DavWriteCapabilities {
                partial_put: DavPartialPutCapability::Disabled,
                patch: DavPatchCapability::Disabled,
                private_update_range: DavPrivateUpdateRangeCapability::Disabled,
            },
            compliance: DavComplianceClasses {
                class1: false,
                class3: false,
            },
        }
    }
}
