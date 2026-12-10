//! Failures raised while planning, evaluating, and gating capabilities.

use crate::discovery::extension::DavExtensionPackage;
use crate::ports::backend::DavBackendError;
use crate::wire::request::DavMethod;

use super::DavResourceState;

/// Failure raised when a product declaration violates the protocol model.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DavCapabilityPlanError {
    /// The declaration omits OPTIONS, which every `WebDAV` target must advertise.
    #[error("OPTIONS must be advertised for every WebDAV target")]
    OptionsMissing,
    /// HEAD is advertised without GET.
    #[error("HEAD requires GET in a WebDAV capability declaration")]
    HeadWithoutGet,
    /// Class 2 locking is advertised without class 1.
    #[error("DAV locking compliance class 2 requires class 1")]
    Class2WithoutClass1,
    /// Class 2 locking is advertised without LOCK and UNLOCK methods.
    #[error("DAV compliance class 2 requires LOCK and UNLOCK methods")]
    Class2WithoutLockMethods,
    /// LOCK or UNLOCK is advertised without class 2 locking.
    #[error("LOCK and UNLOCK require DAV compliance class 2")]
    LockMethodsWithoutClass2,
    /// Class 3 is advertised without class 1.
    #[error("DAV compliance class 3 requires class 1")]
    Class3WithoutClass1,
    /// An RFC extension package is advertised without class 1.
    #[error("RFC extension {package:?} requires class 1")]
    ExtensionWithoutClass1 {
        /// Package that requires class 1.
        package: DavExtensionPackage,
    },
    /// An extension package is advertised without its prerequisite package.
    #[error("RFC extension {package:?} requires {required:?}")]
    ExtensionMissingPrerequisite {
        /// Package whose prerequisite is missing.
        package: DavExtensionPackage,
        /// Missing prerequisite package.
        required: DavExtensionPackage,
    },
    /// An extension package is advertised for a resource kind it does not apply to.
    #[error("RFC extension {package:?} does not apply to {resource:?}")]
    ExtensionNotApplicable {
        /// Package that does not apply to the target.
        package: DavExtensionPackage,
        /// Resource kind the package does not apply to.
        resource: DavResourceState,
    },
    /// The version-control package is advertised without explicit target versioning facts.
    #[error("the RFC 3253 version-control package requires explicit target versioning facts")]
    VersionControlWithoutTarget,
    /// Target versioning facts are supplied without the version-control package.
    #[error("versioning target facts require the RFC 3253 version-control package")]
    VersioningTargetWithoutPackage,
    /// Automatic versioning is declared for a target that is not checked in or checked out.
    #[error("automatic versioning is only valid for a checked-in or checked-out resource")]
    AutoVersionNotApplicable,
    /// A write-locked versioning target is declared without class 2 locking.
    #[error("a write-locked versioning target requires DAV locking compliance class 2")]
    WriteLockWithoutClass2,
    /// An automatic checkout lock is declared for a target that is not a write-locked checkout.
    #[error("an automatic checkout lock is only valid for a write-locked checked-out resource")]
    AutoCheckoutLockNotApplicable,
    /// The selected auto-version mode can never produce the declared automatic checkout lock.
    #[error(
        "an automatic checkout lock requires an auto-version mode that can leave a locked resource checked out"
    )]
    AutoCheckoutLockWithoutApplicableMode,
    /// Version DELETE policy is declared for a target that is not an immutable version resource.
    #[error("version DELETE policy is only applicable to immutable version resources")]
    VersionDeletePolicyNotApplicable,
    /// VERSION-CONTROL is advertised for a target that is neither versionable nor version-controlled.
    #[error("VERSION-CONTROL is only applicable to versionable or version-controlled resources")]
    VersionControlMethodNotApplicable,
    /// A method is advertised whose RFC extension package is not.
    #[error("method {method:?} requires an applicable RFC extension package")]
    ExtensionMethodWithoutPackage {
        /// Method missing its applicable extension package.
        method: DavMethod,
    },
    /// SEARCH is advertised without the mandatory DAV:basicsearch grammar.
    #[error("SEARCH requires at least DAV:basicsearch")]
    SearchWithoutBasicSearch,
    /// SEARCH grammars are declared without the SEARCH extension package.
    #[error("SEARCH grammars require the SEARCH extension package")]
    SearchGrammarsWithoutPackage,
    /// A SEARCH grammar's coded URL is not a valid absolute URI.
    #[error("SEARCH grammar {index} has invalid coded URL {coded_url:?}")]
    InvalidSearchGrammarCodedUrl {
        /// Position of the invalid grammar in declaration order.
        index: usize,
        /// Rejected coded URL value.
        coded_url: &'static str,
    },
    /// A SEARCH grammar's XML local name is not a valid XML local name.
    #[error("SEARCH grammar {index} has invalid XML local name {xml_local_name:?}")]
    InvalidSearchGrammarXmlLocalName {
        /// Position of the invalid grammar in declaration order.
        index: usize,
        /// Rejected XML local name.
        xml_local_name: &'static str,
    },
    /// A SEARCH grammar's XML namespace is not a valid namespace name.
    #[error("SEARCH grammar {index} has invalid XML namespace {xml_namespace:?}")]
    InvalidSearchGrammarXmlNamespace {
        /// Position of the invalid grammar in declaration order.
        index: usize,
        /// Rejected XML namespace value.
        xml_namespace: &'static str,
    },
    /// Two SEARCH grammars describe the same XML element.
    #[error("SEARCH grammar {index} duplicates grammar {previous_index}")]
    DuplicateSearchGrammar {
        /// Position of the duplicate grammar in declaration order.
        index: usize,
        /// Position of the first grammar describing the same element.
        previous_index: usize,
        /// Duplicated coded URL value.
        coded_url: &'static str,
        /// Duplicated XML namespace value.
        xml_namespace: &'static str,
        /// Duplicated XML local name.
        xml_local_name: &'static str,
    },
    /// Partial PUT is advertised without the PUT method.
    #[error("partial PUT requires the PUT method")]
    PartialPutWithoutPut,
    /// PATCH is advertised without the patch format Forge runs, the sabre/dav partial update.
    #[error(
        "PATCH requires a declared patch format: DavPrivateUpdateRangeCapability::XUpdateRange"
    )]
    PatchWithoutFormats,
    /// Product-declared RFC 5789 patch document formats are refused: no port applies a patch
    /// document yet (the `DavPatchSystem` port, `AsterForge#631`, 0.1.0-beta.2), and Forge leaves
    /// no method for a product to run itself. The sabre/dav partial update is declared with
    /// `DavPrivateUpdateRangeCapability::XUpdateRange` instead.
    #[error("product-declared PATCH formats need the DavPatchSystem port (AsterForge #631)")]
    PatchFormatsWithoutPort,
    /// The sabre/dav `X-Update-Range` partial update is advertised without the PATCH method it
    /// runs on (<https://sabre.io/dav/http-patch/>).
    #[error("X-Update-Range partial updates require the PATCH method")]
    PrivateUpdateRangeWithoutPatch,
    /// A partial update is declared, but the write port its support trait names has no range
    /// write: its `RangeHandle` is `DavNoRangeWrite`. Implement
    /// `DavWriteSystem::open_range_write` with a real `RangeHandle`, or stop declaring the
    /// partial update.
    #[error(
        "a partial update is declared, but its DavWriteSystem has no range write \
         (RangeHandle = DavNoRangeWrite); implement open_range_write or drop the capability"
    )]
    PartialUpdateWithoutRangeWrite,
    /// Runtime class 1 advertising exceeds the provider's static profile.
    #[error("runtime class 1 capability exceeds the provider's static profile")]
    Class1ExceedsProfile,
    /// Runtime class 2 advertising exceeds the provider's static profile.
    #[error("runtime class 2 capability exceeds the provider's static profile")]
    Class2ExceedsProfile,
    /// Runtime class 3 advertising exceeds the provider's static profile.
    #[error("runtime class 3 capability exceeds the provider's static profile")]
    Class3ExceedsProfile,
    /// Runtime extension advertising exceeds the provider's static profile.
    #[error("runtime extension {package:?} exceeds the provider's static profile")]
    ExtensionExceedsProfile {
        /// Package advertised beyond the static profile.
        package: DavExtensionPackage,
    },
    /// Runtime partial PUT advertising exceeds the provider's static profile.
    #[error("runtime partial PUT capability exceeds the provider's static profile")]
    PartialPutExceedsProfile,
    /// Runtime PATCH advertising exceeds the provider's static profile.
    #[error("runtime PATCH capability exceeds the provider's static profile")]
    PatchExceedsProfile,
    /// Runtime private range-update advertising exceeds the provider's static profile.
    #[error("runtime private update-range capability exceeds the provider's static profile")]
    PrivateUpdateRangeExceedsProfile,
    /// A capability value cannot be rendered into its HTTP header representation.
    #[error("capability header representation is invalid")]
    InvalidHeaderRepresentation,
}

/// Failure raised while evaluating a product capability declaration.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DavCapabilityEvaluationError {
    /// The product capability provider failed.
    #[error(transparent)]
    Backend(#[from] DavBackendError),
    /// The declaration violated the protocol model during planning.
    #[error(transparent)]
    Plan(#[from] DavCapabilityPlanError),
}

/// Failure raised when the capability snapshot gates a method.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DavMethodGateError {
    /// The snapshot does not dispatch the requested method for this resource.
    #[error("WebDAV method is not allowed for this resource")]
    MethodNotAllowed,
}
