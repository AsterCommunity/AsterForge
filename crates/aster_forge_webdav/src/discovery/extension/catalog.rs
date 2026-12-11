//! The static RFC descriptor table: per-package methods, live properties, and reports.

use crate::discovery::capability::DavResourceState;
use crate::wire::request::DavMethod;

use super::{
    DavExtensionBodyKind, DavExtensionDescriptor, DavExtensionMethod, DavExtensionPackage,
    DavExtensionSet, DavLiveProperty, DavPreferenceSet, DavReportType, DavResourceStateSet,
};

const ALL_RESOURCES: DavResourceStateSet = DavResourceStateSet::from_states(&[
    DavResourceState::Unmapped,
    DavResourceState::File,
    DavResourceState::Collection,
    DavResourceState::MountRoot,
    DavResourceState::Principal,
    DavResourceState::RedirectReference,
    DavResourceState::AddMemberEndpoint,
]);
const MAPPED_RESOURCES: DavResourceStateSet = DavResourceStateSet::from_states(&[
    DavResourceState::File,
    DavResourceState::Collection,
    DavResourceState::MountRoot,
    DavResourceState::Principal,
    DavResourceState::RedirectReference,
]);
const CONTENT_RESOURCES: DavResourceStateSet = DavResourceStateSet::from_states(&[
    DavResourceState::File,
    DavResourceState::Collection,
    DavResourceState::MountRoot,
]);
const COLLECTIONS: DavResourceStateSet =
    DavResourceStateSet::from_states(&[DavResourceState::Collection, DavResourceState::MountRoot]);
const UNMAPPED: DavResourceStateSet =
    DavResourceStateSet::from_states(&[DavResourceState::Unmapped]);
const ORDERABLE: DavResourceStateSet = DavResourceStateSet::from_states(&[
    DavResourceState::Unmapped,
    DavResourceState::Collection,
    DavResourceState::MountRoot,
]);
const REDIRECT_TARGETS: DavResourceStateSet = DavResourceStateSet::from_states(&[
    DavResourceState::Unmapped,
    DavResourceState::File,
    DavResourceState::Collection,
    DavResourceState::MountRoot,
    DavResourceState::Principal,
    DavResourceState::RedirectReference,
]);
const ADD_MEMBER_TARGETS: DavResourceStateSet = DavResourceStateSet::from_states(&[
    DavResourceState::Collection,
    DavResourceState::MountRoot,
    DavResourceState::AddMemberEndpoint,
]);

const XML: DavExtensionBodyKind = DavExtensionBodyKind::Xml;

const ACL_METHODS: &[DavExtensionMethod] = &[
    DavExtensionMethod {
        method: DavMethod::Acl,
        resources: MAPPED_RESOURCES,
        body: XML,
    },
    DavExtensionMethod {
        method: DavMethod::Report,
        resources: MAPPED_RESOURCES,
        body: XML,
    },
];
const VERSION_CONTROL_METHODS: &[DavExtensionMethod] = &[
    DavExtensionMethod {
        method: DavMethod::VersionControl,
        resources: CONTENT_RESOURCES.union(UNMAPPED),
        body: XML,
    },
    DavExtensionMethod {
        method: DavMethod::Report,
        resources: CONTENT_RESOURCES,
        body: XML,
    },
];
const CHECKOUT_METHODS: &[DavExtensionMethod] = &[
    DavExtensionMethod {
        method: DavMethod::Checkout,
        resources: CONTENT_RESOURCES,
        body: XML,
    },
    DavExtensionMethod {
        method: DavMethod::Checkin,
        resources: CONTENT_RESOURCES,
        body: XML,
    },
    DavExtensionMethod {
        method: DavMethod::Uncheckout,
        resources: CONTENT_RESOURCES,
        body: XML,
    },
];
const WORKSPACE_METHODS: &[DavExtensionMethod] = &[DavExtensionMethod {
    method: DavMethod::Mkworkspace,
    resources: UNMAPPED,
    body: XML,
}];
const UPDATE_METHODS: &[DavExtensionMethod] = &[DavExtensionMethod {
    method: DavMethod::Update,
    resources: CONTENT_RESOURCES,
    body: XML,
}];
const LABEL_METHODS: &[DavExtensionMethod] = &[DavExtensionMethod {
    method: DavMethod::Label,
    resources: CONTENT_RESOURCES,
    body: XML,
}];
const WORKING_RESOURCE_METHODS: &[DavExtensionMethod] = CHECKOUT_METHODS;
const MERGE_METHODS: &[DavExtensionMethod] = &[DavExtensionMethod {
    method: DavMethod::Merge,
    resources: CONTENT_RESOURCES,
    body: XML,
}];
const BASELINE_METHODS: &[DavExtensionMethod] = &[DavExtensionMethod {
    method: DavMethod::BaselineControl,
    resources: COLLECTIONS,
    body: XML,
}];
const ACTIVITY_METHODS: &[DavExtensionMethod] = &[DavExtensionMethod {
    method: DavMethod::Mkactivity,
    resources: UNMAPPED,
    body: XML,
}];
const SEARCH_METHODS: &[DavExtensionMethod] = &[DavExtensionMethod {
    method: DavMethod::Search,
    resources: MAPPED_RESOURCES,
    body: XML,
}];
const SYNC_METHODS: &[DavExtensionMethod] = &[DavExtensionMethod {
    method: DavMethod::Report,
    resources: COLLECTIONS,
    body: XML,
}];
const EXTENDED_MKCOL_METHODS: &[DavExtensionMethod] = &[DavExtensionMethod {
    method: DavMethod::Mkcol,
    resources: UNMAPPED,
    body: XML,
}];
const ORDERED_METHODS: &[DavExtensionMethod] = &[DavExtensionMethod {
    method: DavMethod::Orderpatch,
    resources: COLLECTIONS,
    body: XML,
}];
const REDIRECT_METHODS: &[DavExtensionMethod] = &[
    DavExtensionMethod {
        method: DavMethod::Mkredirectref,
        resources: UNMAPPED,
        body: XML,
    },
    DavExtensionMethod {
        method: DavMethod::Updateredirectref,
        resources: DavResourceStateSet::from_states(&[DavResourceState::RedirectReference]),
        body: XML,
    },
];
const BIND_METHODS: &[DavExtensionMethod] = &[
    DavExtensionMethod {
        method: DavMethod::Bind,
        resources: COLLECTIONS,
        body: XML,
    },
    DavExtensionMethod {
        method: DavMethod::Unbind,
        resources: COLLECTIONS,
        body: XML,
    },
    DavExtensionMethod {
        method: DavMethod::Rebind,
        resources: COLLECTIONS,
        body: XML,
    },
];
const ADD_MEMBER_METHODS: &[DavExtensionMethod] = &[DavExtensionMethod {
    method: DavMethod::Post,
    resources: DavResourceStateSet::from_states(&[DavResourceState::AddMemberEndpoint]),
    body: DavExtensionBodyKind::Stream,
}];

const ACL_PROPERTIES: &[DavLiveProperty] = &[
    DavLiveProperty::AlternateUriSet,
    DavLiveProperty::PrincipalUrl,
    DavLiveProperty::GroupMemberSet,
    DavLiveProperty::GroupMembership,
    DavLiveProperty::Owner,
    DavLiveProperty::Group,
    DavLiveProperty::SupportedPrivilegeSet,
    DavLiveProperty::CurrentUserPrivilegeSet,
    DavLiveProperty::Acl,
    DavLiveProperty::AclRestrictions,
    DavLiveProperty::InheritedAclSet,
    DavLiveProperty::PrincipalCollectionSet,
];
const VERSION_CONTROL_PROPERTIES: &[DavLiveProperty] = &[
    DavLiveProperty::Comment,
    DavLiveProperty::CreatorDisplayName,
    DavLiveProperty::SupportedMethodSet,
    DavLiveProperty::SupportedLivePropertySet,
    DavLiveProperty::SupportedReportSet,
    DavLiveProperty::CheckedIn,
    DavLiveProperty::AutoVersion,
    DavLiveProperty::CheckedOut,
    DavLiveProperty::PredecessorSet,
    DavLiveProperty::SuccessorSet,
    DavLiveProperty::CheckoutSet,
    DavLiveProperty::VersionName,
];
const CHECKOUT_PROPERTIES: &[DavLiveProperty] =
    &[DavLiveProperty::CheckoutFork, DavLiveProperty::CheckinFork];
const VERSION_HISTORY_PROPERTIES: &[DavLiveProperty] = &[
    DavLiveProperty::VersionSet,
    DavLiveProperty::RootVersion,
    DavLiveProperty::VersionHistory,
];
const WORKSPACE_PROPERTIES: &[DavLiveProperty] = &[
    DavLiveProperty::WorkspaceCheckoutSet,
    DavLiveProperty::Workspace,
];
const LABEL_PROPERTIES: &[DavLiveProperty] = &[DavLiveProperty::LabelNameSet];
const WORKING_RESOURCE_PROPERTIES: &[DavLiveProperty] = &[DavLiveProperty::AutoUpdate];
const MERGE_PROPERTIES: &[DavLiveProperty] =
    &[DavLiveProperty::MergeSet, DavLiveProperty::AutoMergeSet];
const BASELINE_PROPERTIES: &[DavLiveProperty] = &[
    DavLiveProperty::BaselineControlledCollection,
    DavLiveProperty::SubbaselineSet,
    DavLiveProperty::BaselineCollection,
    DavLiveProperty::VersionControlledConfiguration,
    DavLiveProperty::BaselineControlledCollectionSet,
];
const ACTIVITY_PROPERTIES: &[DavLiveProperty] = &[
    DavLiveProperty::ActivityVersionSet,
    DavLiveProperty::ActivityCheckoutSet,
    DavLiveProperty::SubactivitySet,
    DavLiveProperty::CurrentWorkspaceSet,
    DavLiveProperty::ActivitySet,
    DavLiveProperty::Unreserved,
    DavLiveProperty::CurrentActivitySet,
];
const VCC_PROPERTIES: &[DavLiveProperty] = &[
    DavLiveProperty::EclipsedSet,
    DavLiveProperty::VersionControlledBindingSet,
];
const SEARCH_PROPERTIES: &[DavLiveProperty] = &[DavLiveProperty::SupportedQueryGrammarSet];
const QUOTA_PROPERTIES: &[DavLiveProperty] = &[
    DavLiveProperty::QuotaAvailableBytes,
    DavLiveProperty::QuotaUsedBytes,
];
const SYNC_PROPERTIES: &[DavLiveProperty] = &[DavLiveProperty::SyncToken];
const CURRENT_PRINCIPAL_PROPERTIES: &[DavLiveProperty] = &[DavLiveProperty::CurrentUserPrincipal];
const ORDERED_PROPERTIES: &[DavLiveProperty] = &[DavLiveProperty::OrderingType];
const REDIRECT_PROPERTIES: &[DavLiveProperty] = &[
    DavLiveProperty::RedirectLifetime,
    DavLiveProperty::RefTarget,
];
const BIND_PROPERTIES: &[DavLiveProperty] =
    &[DavLiveProperty::ResourceId, DavLiveProperty::ParentSet];
const ADD_MEMBER_PROPERTIES: &[DavLiveProperty] = &[DavLiveProperty::AddMember];

const ACL_REPORTS: &[DavReportType] = &[
    DavReportType::AclPrincipalPropSet,
    DavReportType::PrincipalMatch,
    DavReportType::PrincipalPropertySearch,
    DavReportType::PrincipalSearchPropertySet,
];
const VERSION_CONTROL_REPORTS: &[DavReportType] =
    &[DavReportType::VersionTree, DavReportType::ExpandProperty];
const VERSION_HISTORY_REPORTS: &[DavReportType] = &[DavReportType::LocateByHistory];
const MERGE_REPORTS: &[DavReportType] = &[DavReportType::MergePreview];
const BASELINE_REPORTS: &[DavReportType] = &[DavReportType::CompareBaseline];
const ACTIVITY_REPORTS: &[DavReportType] = &[DavReportType::LatestActivityVersion];
const SYNC_REPORTS: &[DavReportType] = &[DavReportType::SyncCollection];

const EMPTY_METHODS: &[DavExtensionMethod] = &[];
const EMPTY_PROPERTIES: &[DavLiveProperty] = &[];
const EMPTY_REPORTS: &[DavReportType] = &[];
const VERSION_CONTROL_REQUIRED: DavExtensionSet =
    DavExtensionSet::from_packages(&[DavExtensionPackage::VersionControl]);
const WORKSPACE_REQUIRED: DavExtensionSet = DavExtensionSet::from_packages(&[
    DavExtensionPackage::VersionControl,
    DavExtensionPackage::CheckoutInPlace,
    DavExtensionPackage::VersionHistory,
]);

macro_rules! descriptor {
    (
        $package:expr,
        $rfc:expr,
        $dav_token:expr,
        $prerequisites:expr,
        $resources:expr,
        $methods:expr,
        $live_properties:expr,
        $reports:expr $(,)?
    ) => {
        DavExtensionDescriptor {
            package: $package,
            rfc: $rfc,
            dav_token: $dav_token,
            prerequisites: $prerequisites,
            resources: $resources,
            methods: $methods,
            live_properties: $live_properties,
            reports: $reports,
            preferences: DavPreferenceSet::empty(),
        }
    };
}

pub(super) const DESCRIPTORS: [DavExtensionDescriptor; DavExtensionPackage::COUNT] = [
    descriptor!(
        DavExtensionPackage::AccessControl,
        "RFC 3744",
        Some("access-control"),
        DavExtensionSet::empty(),
        MAPPED_RESOURCES,
        ACL_METHODS,
        ACL_PROPERTIES,
        ACL_REPORTS,
    ),
    descriptor!(
        DavExtensionPackage::VersionControl,
        "RFC 3253 section 3",
        Some("version-control"),
        DavExtensionSet::empty(),
        ALL_RESOURCES,
        VERSION_CONTROL_METHODS,
        VERSION_CONTROL_PROPERTIES,
        VERSION_CONTROL_REPORTS,
    ),
    descriptor!(
        DavExtensionPackage::CheckoutInPlace,
        "RFC 3253 section 4",
        Some("checkout-in-place"),
        VERSION_CONTROL_REQUIRED,
        ALL_RESOURCES,
        CHECKOUT_METHODS,
        CHECKOUT_PROPERTIES,
        EMPTY_REPORTS,
    ),
    descriptor!(
        DavExtensionPackage::VersionHistory,
        "RFC 3253 section 5",
        Some("version-history"),
        VERSION_CONTROL_REQUIRED,
        ALL_RESOURCES,
        EMPTY_METHODS,
        VERSION_HISTORY_PROPERTIES,
        VERSION_HISTORY_REPORTS,
    ),
    descriptor!(
        DavExtensionPackage::Workspace,
        "RFC 3253 section 6",
        Some("workspace"),
        WORKSPACE_REQUIRED,
        ALL_RESOURCES,
        WORKSPACE_METHODS,
        WORKSPACE_PROPERTIES,
        EMPTY_REPORTS,
    ),
    descriptor!(
        DavExtensionPackage::Update,
        "RFC 3253 section 7",
        Some("update"),
        VERSION_CONTROL_REQUIRED,
        ALL_RESOURCES,
        UPDATE_METHODS,
        EMPTY_PROPERTIES,
        EMPTY_REPORTS,
    ),
    descriptor!(
        DavExtensionPackage::Label,
        "RFC 3253 section 8",
        Some("label"),
        VERSION_CONTROL_REQUIRED,
        ALL_RESOURCES,
        LABEL_METHODS,
        LABEL_PROPERTIES,
        EMPTY_REPORTS,
    ),
    descriptor!(
        DavExtensionPackage::WorkingResource,
        "RFC 3253 section 9",
        Some("working-resource"),
        VERSION_CONTROL_REQUIRED,
        ALL_RESOURCES,
        WORKING_RESOURCE_METHODS,
        WORKING_RESOURCE_PROPERTIES,
        EMPTY_REPORTS,
    ),
    descriptor!(
        DavExtensionPackage::Merge,
        "RFC 3253 section 11",
        Some("merge"),
        VERSION_CONTROL_REQUIRED,
        ALL_RESOURCES,
        MERGE_METHODS,
        MERGE_PROPERTIES,
        MERGE_REPORTS,
    ),
    descriptor!(
        DavExtensionPackage::Baseline,
        "RFC 3253 section 12",
        Some("baseline"),
        VERSION_CONTROL_REQUIRED,
        ALL_RESOURCES,
        BASELINE_METHODS,
        BASELINE_PROPERTIES,
        BASELINE_REPORTS,
    ),
    descriptor!(
        DavExtensionPackage::Activity,
        "RFC 3253 section 13",
        Some("activity"),
        VERSION_CONTROL_REQUIRED,
        ALL_RESOURCES,
        ACTIVITY_METHODS,
        ACTIVITY_PROPERTIES,
        ACTIVITY_REPORTS,
    ),
    descriptor!(
        DavExtensionPackage::VersionControlledCollection,
        "RFC 3253 section 14",
        Some("version-controlled-collection"),
        VERSION_CONTROL_REQUIRED,
        ALL_RESOURCES,
        EMPTY_METHODS,
        VCC_PROPERTIES,
        EMPTY_REPORTS,
    ),
    descriptor!(
        DavExtensionPackage::Search,
        "RFC 5323",
        None,
        DavExtensionSet::empty(),
        MAPPED_RESOURCES,
        SEARCH_METHODS,
        SEARCH_PROPERTIES,
        EMPTY_REPORTS,
    ),
    descriptor!(
        DavExtensionPackage::Quota,
        "RFC 4331",
        None,
        DavExtensionSet::empty(),
        CONTENT_RESOURCES,
        EMPTY_METHODS,
        QUOTA_PROPERTIES,
        EMPTY_REPORTS,
    ),
    descriptor!(
        DavExtensionPackage::CollectionSync,
        "RFC 6578",
        None,
        DavExtensionSet::empty(),
        COLLECTIONS,
        SYNC_METHODS,
        SYNC_PROPERTIES,
        SYNC_REPORTS,
    ),
    descriptor!(
        DavExtensionPackage::ExtendedMkcol,
        "RFC 5689",
        Some("extended-mkcol"),
        DavExtensionSet::empty(),
        UNMAPPED,
        EXTENDED_MKCOL_METHODS,
        EMPTY_PROPERTIES,
        EMPTY_REPORTS,
    ),
    descriptor!(
        DavExtensionPackage::CurrentPrincipal,
        "RFC 5397",
        None,
        DavExtensionSet::empty(),
        MAPPED_RESOURCES,
        EMPTY_METHODS,
        CURRENT_PRINCIPAL_PROPERTIES,
        EMPTY_REPORTS,
    ),
    descriptor!(
        DavExtensionPackage::OrderedCollections,
        "RFC 3648",
        Some("ordered-collections"),
        DavExtensionSet::empty(),
        ORDERABLE,
        ORDERED_METHODS,
        ORDERED_PROPERTIES,
        EMPTY_REPORTS,
    ),
    descriptor!(
        DavExtensionPackage::RedirectReferences,
        "RFC 4437",
        Some("redirectrefs"),
        DavExtensionSet::empty(),
        REDIRECT_TARGETS,
        REDIRECT_METHODS,
        REDIRECT_PROPERTIES,
        EMPTY_REPORTS,
    ),
    descriptor!(
        DavExtensionPackage::Bindings,
        "RFC 5842",
        Some("bind"),
        DavExtensionSet::empty(),
        MAPPED_RESOURCES,
        BIND_METHODS,
        BIND_PROPERTIES,
        EMPTY_REPORTS,
    ),
    descriptor!(
        DavExtensionPackage::AddMember,
        "RFC 5995",
        None,
        DavExtensionSet::empty(),
        ADD_MEMBER_TARGETS,
        ADD_MEMBER_METHODS,
        ADD_MEMBER_PROPERTIES,
        EMPTY_REPORTS,
    ),
    DavExtensionDescriptor {
        package: DavExtensionPackage::Prefer,
        rfc: "RFC 8144",
        dav_token: None,
        prerequisites: DavExtensionSet::empty(),
        resources: ALL_RESOURCES,
        methods: EMPTY_METHODS,
        live_properties: EMPTY_PROPERTIES,
        reports: EMPTY_REPORTS,
        preferences: DavPreferenceSet::all(),
    },
];
